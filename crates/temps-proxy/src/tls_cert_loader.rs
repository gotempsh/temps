// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::Result;
use moka::future::Cache;
use pingora_openssl::error::ErrorStack;
use pingora_openssl::pkey::{PKey, Private};
use pingora_openssl::x509::X509;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::io::BufReader;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use temps_database::DbConnection;
use temps_entities::{dns_managed_record_states, domains};
use tracing::{debug, warn};

/// Positive certificate cache TTL. Cert renewals happen weeks before expiry, so
/// 5 minutes of staleness is safe and eliminates up to 2 Postgres round-trips per
/// new TLS connection.
const CERT_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Negative certificate cache TTL. Kept short (30 s) so on-demand cert issuance
/// (ADR-018, `on_demand_cert.rs`) is picked up quickly after background provisioning
/// completes. A newly-issued cert becomes visible to clients within at most 30 s
/// after issuance, consistent with the on-demand "first request fails fast, retry
/// succeeds" contract in ADR-018 §1.
pub(crate) const CERT_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Upper bound on domains held in the positive cert cache. Keeps memory bounded
/// even on installs with many custom domains.
const CERT_CACHE_MAX_CAPACITY: u64 = 1_000;
const ORIGIN_CERT_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Upper bound on SNIs held in the negative cert cache. Limits memory under
/// random-SNI scan conditions; the max is generous because entries are tiny
/// (one String key + unit value).
const CERT_NEGATIVE_CACHE_MAX_CAPACITY: u64 = 10_000;

/// TTL for the last-known-good fallback cache.
///
/// Entries in this cache are only consulted when `find_certificate_raw` returns
/// a DB *error* (not a clean "no rows" response). Cert renewals happen weeks
/// before expiry, so 24 hours is safely within any real-world Postgres outage
/// while still ensuring the entry will eventually age out if the domain is truly
/// decommissioned after a prolonged downtime.
///
/// A no-TTL (infinite) entry was considered but rejected: a 24-hour bound keeps
/// memory usage predictable and ensures entries don't survive far beyond the
/// cert's own validity window under catastrophic failure scenarios.
const CERT_LKG_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Which variant of [`PrivateKeyDer`] was parsed from the PEM. Stored alongside
/// the raw DER bytes so [`CachedCert::to_rustls`] can reconstruct the correct
/// typed key without re-parsing the PEM.
#[derive(Clone, Debug)]
enum CachedKeyType {
    Pkcs1,
    Sec1,
    Pkcs8,
}

/// In-memory representation of a cached TLS certificate entry.
///
/// Stores raw DER bytes rather than the parsed rustls types because
/// [`PrivateKeyDer`] is not [`Clone`] and therefore cannot be held directly in a
/// moka cache value. On a cache hit, the bytes are cheaply copied from the shared
/// [`Arc`] to construct fresh [`CertificateDer`] / [`PrivateKeyDer`] values — one
/// heap copy instead of a Postgres round-trip plus AES-GCM decryption plus PEM parse.
///
/// The [`Arc`] wrapper (used as the actual cache value type) means all concurrent
/// callers that hit the same cache entry share one allocation; cloning an
/// `Arc<CachedCert>` is a single atomic increment.
#[derive(Clone, Debug)]
pub struct CachedCert {
    /// DER bytes for each certificate in the chain, leaf certificate first.
    cert_ders: Vec<Vec<u8>>,
    /// Raw private key DER bytes.
    key_der: Vec<u8>,
    /// Which [`PrivateKeyDer`] sub-type to reconstruct from `key_der`.
    key_type: CachedKeyType,
    /// The chain and key parsed into OpenSSL objects on first use. Parsing
    /// the DER on every handshake cost more than the handshake's own
    /// signature; the parsed objects are reference counted, so handing them
    /// to each connection is a refcount increment.
    openssl: OnceLock<Result<TlsIdentity, ErrorStack>>,
}

/// A certificate chain and its private key, parsed for OpenSSL.
#[derive(Clone, Debug)]
pub struct TlsIdentity {
    /// The leaf certificate first, then the chain.
    pub chain: Vec<X509>,
    pub key: PKey<Private>,
}

impl TlsIdentity {
    fn from_der(cert_ders: &[Vec<u8>], key_der: &[u8]) -> Result<Self, ErrorStack> {
        let chain = cert_ders
            .iter()
            .map(|der| X509::from_der(der))
            .collect::<Result<Vec<_>, _>>()?;
        let key = PKey::private_key_from_der(key_der)?;
        Ok(Self { chain, key })
    }
}

impl CachedCert {
    fn new(cert_ders: Vec<Vec<u8>>, key_der: Vec<u8>, key_type: CachedKeyType) -> Self {
        Self {
            cert_ders,
            key_der,
            key_type,
            openssl: OnceLock::new(),
        }
    }

    /// The chain and key as OpenSSL objects, parsed on the first call and
    /// shared by every later one.
    pub fn openssl_identity(&self) -> Result<&TlsIdentity, ErrorStack> {
        self.openssl
            .get_or_init(|| TlsIdentity::from_der(&self.cert_ders, &self.key_der))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Reconstruct owned rustls TLS types from the cached raw bytes.
    ///
    /// Each call copies the stored byte slices out of the `Arc`, so the returned
    /// values are fully owned and independent. This is the only allocation on a
    /// cache hit.
    pub fn to_rustls(&self) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
        let certs: Vec<CertificateDer<'static>> = self
            .cert_ders
            .iter()
            .map(|der| CertificateDer::from(der.clone()))
            .collect();

        let key_bytes = self.key_der.clone();
        let key: PrivateKeyDer<'static> = match self.key_type {
            CachedKeyType::Pkcs1 => rustls::pki_types::PrivatePkcs1KeyDer::from(key_bytes).into(),
            CachedKeyType::Sec1 => rustls::pki_types::PrivateSec1KeyDer::from(key_bytes).into(),
            CachedKeyType::Pkcs8 => rustls::pki_types::PrivatePkcs8KeyDer::from(key_bytes).into(),
        };

        Ok((certs, key))
    }
}

/// Certificate loader that fetches TLS certificates from the database with an
/// in-memory moka cache to eliminate per-connection Postgres round-trips on the
/// TLS SNI hot path.
///
/// ## Caching strategy
///
/// - **Positive results** (cert found): cached for 5 minutes keyed by the resolved
///   domain string (exact SNI, or `*.base.domain` for a wildcard match). Renewals
///   happen weeks before expiry, so 5-minute staleness is acceptable.
///
/// - **Negative results** (no cert): cached for 30 seconds keyed by the SNI. Short
///   TTL so on-demand issuance (ADR-018) is picked up quickly — a newly-provisioned
///   cert is visible within ~30 s of the background job completing.
///
/// - **Last-known-good fallback** (DB *error* only): every successful positive cache
///   population also writes to `last_known_good` with a 24-hour TTL. When the
///   5-minute `cert_cache` entry has expired *and* the DB call errors (e.g. Postgres
///   is down), `load_certificate` checks `last_known_good` for the same key and
///   serves the stale cert rather than failing the TLS handshake. This is the same
///   resilience pattern used by [`crate::service::cert_host_cache::CertHostCache`]'s
///   `ArcSwap` snapshot — we never go "blank" just because a refresh errored.
///
///   The fallback is only consulted on a DB *error*. A clean "no rows" response still
///   populates the `negative_cache` and returns `None` exactly as today.
///
/// ## Key separation
///
/// Exact-match hits are cached under the literal SNI key. Wildcard hits are cached
/// under the wildcard key (`*.base.domain`), so multiple SNIs that share the same
/// wildcard cert benefit from a single cache entry rather than duplicating it.
/// The two-step exact-first / wildcard-second resolution order is preserved.
pub struct CertificateLoader {
    db: Arc<DbConnection>,
    encryption_service: Arc<temps_core::EncryptionService>,
    /// Positive cache: resolved domain → Arc<cached cert+key bytes>. TTL 5 min.
    cert_cache: Cache<String, Arc<CachedCert>>,
    /// Negative cache: SNI → () (presence = no cert found). TTL 30 s.
    negative_cache: Cache<String, ()>,
    /// Last-known-good fallback: resolved domain → Arc<cached cert+key bytes>.
    /// TTL 24 h. Only consulted when `find_certificate_raw` returns a DB *error*
    /// after the primary `cert_cache` entry has expired. Populated in parallel with
    /// every `cert_cache` write so it always holds the most recently successful cert.
    last_known_good: Cache<String, Arc<CachedCert>>,
    /// One generated origin certificate per proxied hostname (its only SAN).
    /// Only hostnames on the exact managed-record allowlist reach it, so
    /// attacker-chosen SNIs cannot trigger key generation, and the capacity
    /// bound caps memory. Also the DB-error fallback for those hostnames.
    origin_cert_cache: Cache<String, Arc<CachedCert>>,
}

impl CertificateLoader {
    /// Create a new [`CertificateLoader`] with production cache TTLs
    /// (5 min positive, 30 s negative).
    pub fn new(
        db: Arc<DbConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self::new_with_ttls(
            db,
            encryption_service,
            CERT_CACHE_TTL,
            CERT_NEGATIVE_CACHE_TTL,
        )
    }

    /// Internal constructor that accepts explicit TTLs, used by tests to shorten
    /// the negative-cache or positive-cache TTL to observable durations.
    ///
    /// The `last_known_good` cache always uses [`CERT_LKG_TTL`] (24 h) — it is not
    /// configurable per-call because its whole purpose is a long-lived safety net.
    fn new_with_ttls(
        db: Arc<DbConnection>,
        encryption_service: Arc<temps_core::EncryptionService>,
        cert_ttl: Duration,
        negative_ttl: Duration,
    ) -> Self {
        let cert_cache = Cache::builder()
            .max_capacity(CERT_CACHE_MAX_CAPACITY)
            .time_to_live(cert_ttl)
            .build();
        let negative_cache = Cache::builder()
            .max_capacity(CERT_NEGATIVE_CACHE_MAX_CAPACITY)
            .time_to_live(negative_ttl)
            .build();
        let last_known_good = Cache::builder()
            .max_capacity(CERT_CACHE_MAX_CAPACITY)
            .time_to_live(CERT_LKG_TTL)
            .build();
        let origin_cert_cache = Cache::builder()
            .max_capacity(CERT_CACHE_MAX_CAPACITY)
            .time_to_live(ORIGIN_CERT_CACHE_TTL)
            .build();
        Self {
            db,
            encryption_service,
            cert_cache,
            negative_cache,
            last_known_good,
            origin_cert_cache,
        }
    }

    /// Explicitly invalidate cached data for `domain`. Call this at cert-provisioning
    /// and renewal sites to make newly-issued certs visible before the TTL expires.
    ///
    /// Removes `domain` from all caches (primary, negative, and last-known-good) and
    /// also removes the wildcard form of `domain` from the positive and
    /// last-known-good caches. Silently no-ops for entries not present.
    pub async fn invalidate(&self, domain: &str) {
        self.cert_cache.invalidate(domain).await;
        self.negative_cache.invalidate(domain).await;
        self.last_known_good.invalidate(domain).await;
        if let Some(wildcard) = self.get_wildcard_domain(domain) {
            self.cert_cache.invalidate(&wildcard).await;
            self.last_known_good.invalidate(&wildcard).await;
        }
        // A wildcard certificate can also serve its base name, cached under
        // that name ([`Self::load_base_name_wildcard`]): a new or renewed
        // `*.example.com` must reach `example.com` as well.
        if let Some(base) = domain.strip_prefix("*.") {
            self.cert_cache.invalidate(base).await;
            self.negative_cache.invalidate(base).await;
            self.last_known_good.invalidate(base).await;
        }
    }

    /// Load certificate for a given SNI hostname.
    ///
    /// Supports both exact matches and wildcard certificates (exact checked first).
    /// Results are served from the in-memory cache when available:
    ///
    /// - Positive hits (cert found): 5-minute TTL, keyed by resolved domain.
    /// - Negative hits (no cert): 30-second TTL, keyed by the SNI.
    ///
    /// ## DB-error resilience
    ///
    /// If the primary `cert_cache` entry has expired *and* the DB call errors (e.g.
    /// Postgres is down or the connection pool times out), this method checks
    /// `last_known_good` for the same key. If a previously-successful cert exists
    /// there, it is returned with a `warn!` log — the TLS handshake succeeds at the
    /// cost of serving a potentially-stale cert (still valid for weeks; renewals are
    /// automatic). If no last-known-good entry exists for this SNI (it has never been
    /// successfully cached before), the DB error is propagated unchanged.
    ///
    /// This behaviour mirrors [`crate::service::cert_host_cache::CertHostCache`]'s
    /// `ArcSwap` snapshot: we never go dark just because a background refresh failed.
    pub async fn load_certificate(
        &self,
        sni: &str,
    ) -> Result<Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>> {
        self.load_cached(sni)
            .await?
            .map(|cached| cached.to_rustls())
            .transpose()
    }

    /// The cached certificate entry for `sni`, resolved like
    /// [`Self::load_certificate`]. The entry is shared by every handshake
    /// for the same domain, so its OpenSSL objects (see
    /// [`CachedCert::openssl_identity`]) are parsed once per cache entry, not
    /// once per handshake.
    pub async fn load_cached(&self, sni: &str) -> Result<Option<Arc<CachedCert>>> {
        debug!("Loading certificate for SNI: {}", sni);

        // Fast path 1: SNI is in the negative cache — no cert exists for this host.
        // Checking this first avoids two cache lookups on the common miss path.
        if self.negative_cache.get(sni).await.is_some() {
            debug!("Certificate negative-cache hit for SNI: {}", sni);
            return Ok(None);
        }

        // Fast path 2: exact domain is in the positive cache.
        if let Some(cached) = self.cert_cache.get(sni).await {
            debug!("Certificate cache hit (exact) for SNI: {}", sni);
            return Ok(Some(cached));
        }

        // Fast path 3: wildcard form is in the positive cache. This benefits all
        // SNIs that share the same wildcard cert without duplicating the entry.
        if let Some(wildcard) = self.get_wildcard_domain(sni) {
            if let Some(cached) = self.cert_cache.get(&wildcard).await {
                debug!(
                    "Certificate cache hit (wildcard {}) for SNI: {}",
                    wildcard, sni
                );
                return Ok(Some(cached));
            }
        }

        // Cache miss: fall through to database. Exact match first (DB query 1).
        let exact_raw = match self.find_certificate_raw(sni).await {
            Ok(opt) => opt,
            Err(e) => {
                // DB error (e.g. connection-pool timeout while Postgres is down).
                // Check last_known_good before propagating so an existing cert can
                // keep serving the TLS handshake even if Postgres is temporarily
                // unavailable.
                warn!(
                    sni = sni,
                    error = %e,
                    "DB error during exact certificate lookup; checking last-known-good cache"
                );
                if let Some(lkg) = self.last_known_good.get(sni).await {
                    warn!(
                        sni = sni,
                        "Serving stale last-known-good certificate for SNI due to DB error"
                    );
                    return Ok(Some(lkg));
                }
                // Nothing to fall back to — propagate the DB error.
                return Err(e);
            }
        };
        if let Some((key_type, cert_ders, key_der)) = exact_raw {
            let cached = Arc::new(CachedCert::new(cert_ders, key_der, key_type));
            self.cert_cache
                .insert(sni.to_string(), Arc::clone(&cached))
                .await;
            self.last_known_good
                .insert(sni.to_string(), Arc::clone(&cached))
                .await;
            return Ok(Some(cached));
        }

        // Wildcard match (DB query 2). Cache under the wildcard key so future
        // lookups for any SNI with the same base domain benefit.
        if let Some(wildcard_domain) = self.get_wildcard_domain(sni) {
            debug!("Trying wildcard certificate for: {}", wildcard_domain);
            let wildcard_raw = match self.find_certificate_raw(&wildcard_domain).await {
                Ok(opt) => opt,
                Err(e) => {
                    // DB error on wildcard lookup — same resilience pattern as the
                    // exact-match path above: fall back to last_known_good if
                    // available, otherwise propagate.
                    warn!(
                        sni = sni,
                        wildcard_key = %wildcard_domain,
                        error = %e,
                        "DB error during wildcard certificate lookup; checking last-known-good cache"
                    );
                    if let Some(lkg) = self.last_known_good.get(&wildcard_domain).await {
                        warn!(
                            sni = sni,
                            wildcard_key = %wildcard_domain,
                            "Serving stale last-known-good wildcard certificate for SNI due to DB error"
                        );
                        return Ok(Some(lkg));
                    }
                    // A certificate served from the wildcard named after the
                    // SNI is kept under the SNI itself; the exact lookup found
                    // no row, so that entry is the one to fall back to.
                    if let Some(lkg) = self.last_known_good.get(sni).await {
                        warn!(
                            sni = sni,
                            "Serving stale last-known-good certificate for SNI due to DB error"
                        );
                        return Ok(Some(lkg));
                    }
                    // Nothing to fall back to — propagate the DB error.
                    return Err(e);
                }
            };
            if let Some((key_type, cert_ders, key_der)) = wildcard_raw {
                let cached = Arc::new(CachedCert::new(cert_ders, key_der, key_type));
                self.cert_cache
                    .insert(wildcard_domain.clone(), Arc::clone(&cached))
                    .await;
                self.last_known_good
                    .insert(wildcard_domain, Arc::clone(&cached))
                    .await;
                return Ok(Some(cached));
            }
        }

        // The wildcard named after the SNI itself (`example.com` →
        // `*.example.com`), when its certificate lists the SNI (DB query 3).
        if let Some(cached) = self.load_base_name_wildcard(sni).await? {
            return Ok(Some(cached));
        }

        // Cloudflare-proxied managed names terminate public TLS at Cloudflare.
        // Serve an install-generated self-signed origin certificate for the
        // exact hostname so Cloudflare "Full" mode can connect without
        // consuming a Let's Encrypt order for every generated deployment
        // hostname. Returning a cert here also prevents DynamicCertLoader from
        // enqueueing on-demand ACME.
        let hostname = normalize_sni(sni);
        match self.proxied_managed_zone(&hostname).await {
            Ok(Some(zone)) => {
                let cached = self.origin_cert_for(&hostname, &zone).await?;
                self.cert_cache
                    .insert(sni.to_string(), Arc::clone(&cached))
                    .await;
                // Lets the exact-lookup error path above keep serving this
                // hostname through a database outage.
                self.last_known_good
                    .insert(sni.to_string(), Arc::clone(&cached))
                    .await;
                debug!(sni, zone, "serving managed-zone origin certificate");
                return Ok(Some(cached));
            }
            Ok(None) => {}
            Err(error) => {
                if let Some(cached) = self.origin_cert_cache.get(&hostname).await {
                    warn!(
                        sni,
                        error = %error,
                        "DB error while checking the managed-zone allowlist; serving the cached origin certificate"
                    );
                    return Ok(Some(cached));
                }
                return Err(error);
            }
        }

        warn!("No certificate found for SNI: {}", sni);
        // Cache the negative outcome so repeated TLS handshakes for unknown SNIs
        // (e.g. bots scanning by IP, or on-demand cert provisioning in progress)
        // do not pile up into Postgres round-trips.
        self.negative_cache.insert(sni.to_string(), ()).await;
        Ok(None)
    }

    /// The certificate of the wildcard row named after `sni`
    /// ([`domains::base_name_wildcard`]), when that certificate lists `sni`
    /// itself. Temps orders `*.example.com` with `example.com` as a second
    /// name, so the apex is served without a certificate of its own; an
    /// imported wildcard that does not list it is never served for it.
    ///
    /// The names are read once, when the row is loaded, and the result is
    /// cached under `sni` (not the wildcard key, which serves other names
    /// without this check), so a handshake never parses a certificate.
    /// A database error falls back to the last-known-good entry for `sni`,
    /// like the lookups before it.
    async fn load_base_name_wildcard(&self, sni: &str) -> Result<Option<Arc<CachedCert>>> {
        let Some(wildcard_domain) = domains::base_name_wildcard(sni) else {
            return Ok(None);
        };
        let raw = match self.find_certificate_raw(&wildcard_domain).await {
            Ok(raw) => raw,
            Err(e) => {
                warn!(
                    sni = sni,
                    wildcard_key = %wildcard_domain,
                    error = %e,
                    "DB error during base-name wildcard certificate lookup; checking last-known-good cache"
                );
                if let Some(lkg) = self.last_known_good.get(sni).await {
                    return Ok(Some(lkg));
                }
                return Err(e);
            }
        };
        let Some((key_type, cert_ders, key_der)) = raw else {
            return Ok(None);
        };
        let lists_sni = cert_ders
            .first()
            .is_some_and(|leaf| temps_core::certificate_names::der_lists_dns_name(leaf, sni));
        if !lists_sni {
            debug!(
                sni = sni,
                wildcard_key = %wildcard_domain,
                "Wildcard certificate does not list its base name; not serving it for SNI"
            );
            return Ok(None);
        }
        debug!(
            sni = sni,
            wildcard_key = %wildcard_domain,
            "Serving the base-name wildcard certificate for SNI"
        );
        let cached = Arc::new(CachedCert::new(cert_ders, key_der, key_type));
        self.cert_cache
            .insert(sni.to_string(), Arc::clone(&cached))
            .await;
        self.last_known_good
            .insert(sni.to_string(), Arc::clone(&cached))
            .await;
        Ok(Some(cached))
    }

    /// The origin certificate for `hostname`, generated at most once per
    /// hostname while cached.
    ///
    /// `try_get_with` makes generation single-flight: a burst of handshakes
    /// for a hostname that is not cached yet waits on one key generation
    /// instead of each racing to generate (and insert) its own keypair. The
    /// cache is keyed by exact hostname because the certificate's only SAN is
    /// that hostname; entries are bounded by [`CERT_CACHE_MAX_CAPACITY`] and
    /// only ever created for hostnames on the managed-record allowlist.
    async fn origin_cert_for(&self, hostname: &str, zone: &str) -> Result<Arc<CachedCert>> {
        self.origin_cert_cache
            .try_get_with(hostname.to_string(), async {
                let generated = Self::generate_self_signed_origin_cert(hostname)?;
                // Runs only when a certificate is generated, so this is logged
                // once per hostname per cache lifetime, not per handshake.
                warn!(
                    hostname,
                    zone,
                    "Serving a self-signed origin certificate for Cloudflare-proxied hostname {hostname} (zone {zone}). Cloudflare must use SSL/TLS mode \"Full\", not \"Full (strict)\", for this zone, or visitors will get error 526"
                );
                Ok::<_, anyhow::Error>(Arc::new(generated))
            })
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "failed to provide origin certificate for {hostname} in zone {zone}: {error}"
                )
            })
    }

    /// The zone of `normalized_sni` when Temps last wrote it as a
    /// Cloudflare-proxied generated hostname, from its saved record state.
    ///
    /// The saved state records how the record at the provider was written,
    /// so it decides alone. Turning a zone's proxied default or automatic
    /// management off, or removing the zone from Temps, changes no record:
    /// Cloudflare keeps proxying the hostname and still needs an origin
    /// certificate. A sync that rewrites the record unproxied saves
    /// `proxied = false`, which ends it. Only Temps writes these rows, so an
    /// arbitrary SNI never reaches key generation.
    async fn proxied_managed_zone(&self, normalized_sni: &str) -> Result<Option<String>> {
        let state = dns_managed_record_states::Entity::find()
            .filter(dns_managed_record_states::Column::Fqdn.eq(normalized_sni))
            .filter(dns_managed_record_states::Column::Proxied.eq(true))
            .filter(dns_managed_record_states::Column::Controller.eq("generated-hostname"))
            .one(self.db.as_ref())
            .await?;
        Ok(state.map(|state| state.zone))
    }

    fn generate_self_signed_origin_cert(sni: &str) -> Result<CachedCert> {
        // `rcgen::generate_simple_self_signed` with the key algorithm named.
        let (cert, signing_key) = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .and_then(|key| {
                let params = rcgen::CertificateParams::new(vec![sni.to_string()])?;
                Ok((params.self_signed(&key)?, key))
            })
            .map_err(|error| {
                anyhow::anyhow!("failed to generate origin certificate for {sni}: {error}")
            })?;
        Ok(CachedCert::new(
            vec![cert.der().to_vec()],
            signing_key.serialize_der(),
            CachedKeyType::Pkcs8,
        ))
    }

    /// Query the database for a domain row, returning raw DER bytes suitable for
    /// caching when both `certificate` and `private_key` are present.
    ///
    /// Returns `None` if no matching row exists or the row lacks either field.
    ///
    /// Status is intentionally NOT filtered — any row with both fields populated
    /// can serve TLS regardless of ACME lifecycle state. See the original
    /// `find_certificate` rationale:
    /// 1. A cert must not become unserveable while re-issuance is in progress
    ///    (status transitions through non-serving states during the ACME flow).
    /// 2. An `on_demand_failed` row that still holds a valid unexpired cert must
    ///    keep serving rather than going dark.
    async fn find_certificate_raw(
        &self,
        domain: &str,
    ) -> Result<Option<(CachedKeyType, Vec<Vec<u8>>, Vec<u8>)>> {
        // The row the name means by the rule every writer uses
        // (`domains::find_by_name`): the canonical row, else the one legacy
        // row stored with other capitals, so a certificate imported or
        // issued onto such a row is served. Several legacy rows serve none.
        let domain_entity = match domains::find_by_name(self.db.as_ref(), domain).await? {
            domains::NameMatch::One(row) => Some(row),
            domains::NameMatch::None => None,
            domains::NameMatch::Ambiguous { first, second } => {
                warn!(
                    "No certificate served for {}: several stored domains ({} and {}) differ \
                     from it only in case and none is stored as its lowercase form",
                    domain, first, second
                );
                None
            }
        };

        if let Some(domain_row) = domain_entity {
            if let (Some(cert_pem), Some(encrypted_key_pem)) =
                (domain_row.certificate, domain_row.private_key)
            {
                debug!("Found certificate for domain: {}", domain_row.domain);

                let key_pem = self
                    .encryption_service
                    .decrypt_string(&encrypted_key_pem)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to decrypt private key for domain {}: {}",
                            domain_row.domain,
                            e
                        )
                    })?;

                let cert_ders = self.extract_cert_ders(cert_pem.as_bytes())?;
                let (key_type, key_der) = self.extract_key_der(key_pem.as_bytes())?;

                return Ok(Some((key_type, cert_ders, key_der)));
            } else {
                warn!(
                    "Domain {} found but missing certificate or key",
                    domain_row.domain
                );
            }
        }

        Ok(None)
    }

    /// Get wildcard domain from a subdomain.
    /// e.g. `"api.example.com"` → `"*.example.com"`.
    /// Returns `None` for single-label hostnames like `"localhost"`.
    fn get_wildcard_domain(&self, domain: &str) -> Option<String> {
        wildcard_for(domain)
    }

    /// Parse PEM-encoded certificates, returning raw DER bytes for each cert in
    /// the chain (leaf first).
    fn extract_cert_ders(&self, pem_bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut reader = BufReader::new(pem_bytes);
        let ders: Vec<Vec<u8>> = rustls_pemfile::certs(&mut reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("Failed to parse certificates: {}", e))?
            .into_iter()
            .map(|cert| cert.as_ref().to_vec())
            .collect();

        if ders.is_empty() {
            return Err(anyhow::anyhow!("No certificates found in PEM"));
        }

        Ok(ders)
    }

    /// Parse a PEM-encoded private key, returning the raw DER bytes and variant tag.
    fn extract_key_der(&self, pem_bytes: &[u8]) -> Result<(CachedKeyType, Vec<u8>)> {
        let mut reader = BufReader::new(pem_bytes);

        loop {
            match rustls_pemfile::read_one(&mut reader)
                .map_err(|e| anyhow::anyhow!("Failed to parse private key: {}", e))?
            {
                Some(rustls_pemfile::Item::Pkcs1Key(key)) => {
                    return Ok((CachedKeyType::Pkcs1, key.secret_pkcs1_der().to_vec()));
                }
                Some(rustls_pemfile::Item::Pkcs8Key(key)) => {
                    return Ok((CachedKeyType::Pkcs8, key.secret_pkcs8_der().to_vec()));
                }
                Some(rustls_pemfile::Item::Sec1Key(key)) => {
                    return Ok((CachedKeyType::Sec1, key.secret_sec1_der().to_vec()));
                }
                None => break,
                _ => {}
            }
        }

        Err(anyhow::anyhow!("No valid private key found in PEM"))
    }
}

/// Lowercase, trimmed, no trailing dot: the form managed DNS records store.
fn normalize_sni(sni: &str) -> String {
    sni.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Derive the wildcard parent domain from a subdomain.
///
/// Examples:
/// - `"api.example.com"` → `Some("*.example.com")`
/// - `"www.sub.example.com"` → `Some("*.sub.example.com")`
/// - `"localhost"` → `None` (single-label; no parent zone)
///
/// Used by both [`CertificateLoader`] (TLS SNI resolution) and
/// [`crate::service::cert_host_cache::CertHostCache`] (HTTP→HTTPS redirect check)
/// so that both are consistent about what constitutes a wildcard match.
pub(crate) fn wildcard_for(domain: &str) -> Option<String> {
    domains::wildcard_covering(domain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_database::DbConnection;

    const TEST_ENCRYPTION_KEY: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn test_enc() -> Arc<temps_core::EncryptionService> {
        Arc::new(
            temps_core::EncryptionService::new(TEST_ENCRYPTION_KEY)
                .expect("test encryption service"),
        )
    }

    /// Generate a real self-signed certificate and encrypted private key for
    /// `domain` using rcgen + the test EncryptionService. Returns
    /// `(cert_pem, encrypted_key_pem)` ready to embed in a mock [`domains::Model`].
    fn make_test_cert(domain: &str, enc: &temps_core::EncryptionService) -> (String, String) {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![domain.to_string()])
                .expect("rcgen should generate a test certificate");
        let cert_pem = cert.pem();
        let key_pem = signing_key.serialize_pem();
        let encrypted_key = enc.encrypt_string(&key_pem).expect("encrypt test key");
        (cert_pem, encrypted_key)
    }

    /// Build a minimal [`domains::Model`] with the given cert data.
    fn domain_model(domain: &str, cert_pem: &str, enc_key: &str) -> domains::Model {
        let now = Utc::now();
        domains::Model {
            id: 1,
            domain: domain.to_string(),
            certificate: Some(cert_pem.to_string()),
            private_key: Some(enc_key.to_string()),
            expiration_time: None,
            last_renewed: None,
            status: "active".to_string(),
            dns_challenge_token: None,
            dns_challenge_value: None,
            http_challenge_token: None,
            http_challenge_key_authorization: None,
            last_error: None,
            last_error_type: None,
            is_wildcard: false,
            verification_method: "http".to_string(),
            on_demand_backoff_until: None,
            on_demand_failure_streak: 0,
            on_demand_last_failure_at: None,
            failure_cause: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn test_wildcard_domain_extraction() {
        let enc = test_enc();
        let loader = CertificateLoader::new(Arc::new(DbConnection::default()), enc);

        assert_eq!(
            loader.get_wildcard_domain("api.example.com"),
            Some("*.example.com".to_string())
        );
        assert_eq!(
            loader.get_wildcard_domain("www.sub.example.com"),
            Some("*.sub.example.com".to_string())
        );
        assert_eq!(
            loader.get_wildcard_domain("example.com"),
            Some("*.com".to_string())
        );
        // Single-label hostnames have no parent zone.
        assert_eq!(loader.get_wildcard_domain("localhost"), None);
    }

    #[test]
    fn the_openssl_identity_is_parsed_once_and_matches_the_der() {
        let cached = CertificateLoader::generate_self_signed_origin_cert("tls.example.com")
            .expect("generate certificate");

        let first = cached.openssl_identity().expect("parse identity");
        let second = cached.openssl_identity().expect("parse identity again");

        assert!(std::ptr::eq(first, second), "parsed once, then shared");
        assert_eq!(first.chain.len(), 1);
        assert_eq!(
            first.chain[0].to_der().expect("encode leaf"),
            cached.cert_ders[0]
        );
        let leaf_key = first.chain[0].public_key().expect("leaf public key");
        assert!(
            leaf_key.public_eq(&first.key),
            "the key belongs to the leaf"
        );
    }

    #[test]
    fn an_unparsable_certificate_fails_every_time() {
        let cached = CachedCert::new(
            vec![b"not der".to_vec()],
            b"nor this".to_vec(),
            CachedKeyType::Pkcs8,
        );

        assert!(cached.openssl_identity().is_err());
        assert!(cached.openssl_identity().is_err());
    }

    /// The key algorithm is Temps' choice, not whatever `rcgen` defaults to.
    #[test]
    fn a_self_signed_origin_certificate_has_a_p256_key() {
        let cached = CertificateLoader::generate_self_signed_origin_cert("preview.example.com")
            .expect("generate origin certificate");
        let key = rcgen::KeyPair::try_from(cached.key_der.as_slice()).expect("parse key");
        assert_eq!(key.algorithm(), &rcgen::PKCS_ECDSA_P256_SHA256);

        let identity = cached.openssl_identity().expect("parse identity");
        assert!(identity.chain[0]
            .public_key()
            .expect("leaf public key")
            .public_eq(&identity.key));
    }

    #[test]
    fn self_signed_origin_certificate_is_loadable() {
        let cached = CertificateLoader::generate_self_signed_origin_cert("preview.example.com")
            .expect("generate origin certificate");
        let (certificates, key) = cached.to_rustls().expect("parse origin certificate");

        assert_eq!(certificates.len(), 1);
        assert!(!certificates[0].is_empty());
        assert!(!key.secret_der().is_empty());
    }

    fn managed_state(id: i32, fqdn: &str) -> dns_managed_record_states::Model {
        dns_managed_record_states::Model {
            id,
            provider_id: 7,
            zone: "example.com".to_string(),
            name: fqdn.trim_end_matches(".example.com").to_string(),
            fqdn: fqdn.to_string(),
            record_type: "A".to_string(),
            controller: "generated-hostname".to_string(),
            proxied: true,
            updated_at: Utc::now(),
        }
    }

    /// Whether `certificate`'s SANs cover `hostname`, using the same name
    /// check a strict TLS client (Cloudflare "Full (strict)") applies.
    fn valid_for(certificate: &CertificateDer<'_>, hostname: &str) -> bool {
        let parsed = rustls::server::ParsedCertificate::try_from(certificate)
            .expect("parse generated origin certificate");
        let name = rustls::pki_types::ServerName::try_from(hostname.to_string())
            .expect("valid server name");
        rustls::client::verify_server_name(&parsed, &name).is_ok()
    }

    /// Cloudflare "Full (strict)" validates the origin certificate against the
    /// hostname it connects to, so each proxied hostname needs a certificate
    /// whose SAN is that hostname -- not the zone apex shared by all of them.
    #[tokio::test]
    async fn proxied_origin_certificate_names_the_exact_hostname() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
            ])
            .append_query_results([vec![managed_state(1, "one.example.com")]])
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
            ])
            .append_query_results([vec![managed_state(2, "two.example.com")]])
            .into_connection();
        let loader = CertificateLoader::new(Arc::new(db), test_enc());

        let first = loader
            .load_certificate("One.Example.com.")
            .await
            .expect("first allowlisted origin")
            .expect("first origin certificate");
        let second = loader
            .load_certificate("two.example.com")
            .await
            .expect("second allowlisted origin")
            .expect("second origin certificate");

        assert!(valid_for(&first.0[0], "one.example.com"));
        assert!(!valid_for(&first.0[0], "example.com"), "not the zone apex");
        assert!(!valid_for(&first.0[0], "two.example.com"));
        assert!(valid_for(&second.0[0], "two.example.com"));
        assert_ne!(first.0[0].as_ref(), second.0[0].as_ref());
    }

    /// Whether a hostname gets an origin certificate follows its saved record
    /// state alone. The zone's proxied default only decides how the next sync
    /// writes records, so turning it off (which leaves existing records
    /// proxied at Cloudflare) must not take their certificates away.
    #[tokio::test]
    async fn origin_certificate_follows_the_saved_record_state_alone() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    Vec::<domains::Model>::new(),
                    Vec::<domains::Model>::new(),
                    Vec::<domains::Model>::new(),
                ])
                .append_query_results([vec![managed_state(1, "one.example.com")]])
                .into_connection(),
        );
        let loader = CertificateLoader::new(Arc::clone(&db), test_enc());

        let served = loader
            .load_certificate("one.example.com")
            .await
            .expect("allowlisted origin")
            .expect("origin certificate");
        assert!(valid_for(&served.0[0], "one.example.com"));

        drop(loader);
        let statements: Vec<String> = Arc::try_unwrap(db)
            .unwrap_or_else(|_| panic!("the loader was the only other owner"))
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements().iter().map(ToString::to_string))
            .collect();
        assert_eq!(
            statements.len(),
            4,
            "exact, wildcard and base-name wildcard certificate lookups, then the record state: {statements:#?}"
        );
        let allowlist = &statements[3];
        assert!(
            allowlist.contains(r#""dns_managed_record_states"."proxied" = TRUE"#)
                && allowlist
                    .contains(r#""dns_managed_record_states"."controller" = 'generated-hostname'"#),
            "{allowlist}"
        );
        assert!(
            !statements
                .iter()
                .any(|statement| statement.contains("dns_managed_domains")),
            "the zone row must not decide: {statements:#?}"
        );
    }

    /// A burst of handshakes for an uncached hostname must generate one
    /// keypair, not one per handshake.
    #[tokio::test]
    async fn origin_certificate_generation_is_single_flight() {
        let loader = Arc::new(CertificateLoader::new(
            Arc::new(DbConnection::default()),
            test_enc(),
        ));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let loader = Arc::clone(&loader);
                tokio::spawn(async move {
                    loader
                        .origin_cert_for("burst.example.com", "example.com")
                        .await
                        .expect("origin certificate")
                })
            })
            .collect();
        let mut certificates = Vec::new();
        for handle in handles {
            certificates.push(handle.await.expect("join"));
        }
        let first = &certificates[0];
        assert!(
            certificates.iter().all(|cert| Arc::ptr_eq(cert, first)),
            "every concurrent caller must receive the single generated certificate"
        );
        loader.origin_cert_cache.run_pending_tasks().await;
        assert_eq!(loader.origin_cert_cache.entry_count(), 1);
    }

    /// A database outage must not break handshakes for a proxied hostname that
    /// already has an origin certificate, on either lookup that can fail.
    #[tokio::test]
    async fn cached_origin_certificate_survives_database_errors() {
        let outage = || sea_orm::DbErr::Custom("simulated postgres outage".to_string());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Call 1: no stored cert, allowlisted -> origin cert generated.
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
            ])
            .append_query_results([vec![managed_state(1, "one.example.com")]])
            // Call 2: the exact lookup fails -> last-known-good.
            .append_query_errors(vec![outage()])
            // Call 3: certificate lookups succeed, the allowlist query fails
            // -> the cached origin certificate.
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
            ])
            .append_query_errors(vec![outage()])
            .into_connection();
        let loader = CertificateLoader::new_with_ttls(
            Arc::new(db),
            test_enc(),
            Duration::from_millis(1),
            Duration::from_secs(30),
        );

        let first = loader
            .load_certificate("one.example.com")
            .await
            .expect("first load")
            .expect("origin certificate");
        for attempt in ["exact lookup outage", "allowlist outage"] {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let served = loader
                .load_certificate("one.example.com")
                .await
                .unwrap_or_else(|error| panic!("{attempt}: handshake must not fail: {error}"))
                .unwrap_or_else(|| panic!("{attempt}: origin certificate must be served"));
            assert_eq!(served.0[0].as_ref(), first.0[0].as_ref(), "{attempt}");
            // Force the next iteration past the last-known-good fallback.
            loader.last_known_good.invalidate("one.example.com").await;
        }
    }

    /// First call hits the database once (exact match); second call is served
    /// entirely from the positive cache with zero DB queries.
    ///
    /// The MockDatabase queue has exactly ONE result. If the second call somehow
    /// goes to the DB, MockDatabase panics ("transaction log is empty") and the
    /// test fails.
    #[tokio::test]
    async fn test_cache_hit_avoids_second_db_call() {
        let enc = test_enc();
        let (cert_pem, enc_key) = make_test_cert("example.com", &enc);
        let model = domain_model("example.com", &cert_pem, &enc_key);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![model]])
            .into_connection();

        let loader = CertificateLoader::new(Arc::new(db), enc);

        // First load: cache miss → 1 DB query → cert cached under "example.com".
        let first = loader
            .load_certificate("example.com")
            .await
            .expect("first load should succeed");
        assert!(first.is_some(), "first call should return a cert");

        // Second load: positive cache hit → 0 DB queries. If this panics, the
        // cache is not working (MockDatabase empty queue → panic).
        let second = loader
            .load_certificate("example.com")
            .await
            .expect("second load should succeed");
        assert!(
            second.is_some(),
            "second call from cache should return a cert"
        );
    }

    /// A full miss (no cert in DB for either exact or wildcard) is cached in the
    /// negative cache. The second call returns None immediately without touching
    /// the DB.
    ///
    /// The MockDatabase queue has exactly THREE empty results (exact, wildcard and
    /// base-name wildcard lookups on the first call). If the second call goes to
    /// DB, the empty queue causes a panic and the test fails.
    #[tokio::test]
    async fn test_negative_cache_prevents_repeated_db_call() {
        let enc = test_enc();

        // Three empty results: exact "unknown.example.com", wildcard "*.example.com"
        // and base-name wildcard "*.unknown.example.com".
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(), // exact lookup → no row
                Vec::<domains::Model>::new(), // wildcard lookup → no row
                Vec::<domains::Model>::new(), // base-name wildcard lookup → no row
            ])
            .append_query_results([Vec::<dns_managed_record_states::Model>::new()])
            .into_connection();

        let loader = CertificateLoader::new(Arc::new(db), enc);

        // First load: both DB lookups miss → SNI entered into negative cache.
        let first = loader
            .load_certificate("unknown.example.com")
            .await
            .expect("first load should succeed");
        assert!(first.is_none(), "first call should return None (no cert)");

        // Second load: negative cache hit → 0 DB queries.
        let second = loader
            .load_certificate("unknown.example.com")
            .await
            .expect("second load should succeed");
        assert!(
            second.is_none(),
            "second call from negative cache should return None"
        );
    }

    /// After the negative cache entry expires, the loader retries the DB.
    /// Verified by using a 1 ms negative TTL and sleeping past it.
    #[tokio::test]
    async fn test_negative_cache_expiry_retries_db() {
        let enc = test_enc();

        // First call: 3 empty results (exact, wildcard, base-name wildcard) →
        // negative cache. After expiry, second call: 3 more → new negative cache.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(), // call 1 exact
                Vec::<domains::Model>::new(), // call 1 wildcard
                Vec::<domains::Model>::new(), // call 1 base-name wildcard
            ])
            .append_query_results([Vec::<dns_managed_record_states::Model>::new()])
            .append_query_results(vec![
                Vec::<domains::Model>::new(), // call 2 exact (after expiry)
                Vec::<domains::Model>::new(), // call 2 wildcard (after expiry)
                Vec::<domains::Model>::new(), // call 2 base-name wildcard
            ])
            .append_query_results([Vec::<dns_managed_record_states::Model>::new()])
            .into_connection();

        // Negative cache TTL of 1 ms so we can expire it with a short sleep.
        let loader = CertificateLoader::new_with_ttls(
            Arc::new(db),
            enc,
            Duration::from_secs(300), // positive TTL irrelevant here
            Duration::from_millis(1), // negative TTL: expires after 1 ms
        );

        // First call: DB queries → negative cache.
        let first = loader
            .load_certificate("gone.example.com")
            .await
            .expect("first load should succeed");
        assert!(first.is_none());

        // Wait for the negative cache entry to expire.
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Second call: negative cache expired → DB queried again (uses the
        // second set of queued results above).
        let second = loader
            .load_certificate("gone.example.com")
            .await
            .expect("second load after expiry should succeed");
        assert!(second.is_none());
    }

    /// A wildcard cert is cached under the wildcard key (`*.example.com`), not
    /// under the individual SNI. A second lookup from a *different* SNI that
    /// shares the same wildcard base domain finds the cached entry without
    /// touching the DB.
    ///
    /// MockDatabase queue:
    ///  Call 1 ("api.example.com"): exact miss → wildcard hit → cached under "*.example.com"
    ///  Call 2 ("www.example.com"): fast path 3 → wildcard cache hit → 0 DB queries
    #[tokio::test]
    async fn test_wildcard_cert_cached_under_wildcard_key() {
        let enc = test_enc();
        let (cert_pem, enc_key) = make_test_cert("*.example.com", &enc);
        let wildcard_model = domain_model("*.example.com", &cert_pem, &enc_key);

        // Call 1 uses 2 queries: exact miss + wildcard hit.
        // Call 2 should use 0 queries (wildcard cache hit).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(), // "api.example.com" exact → miss
                vec![wildcard_model],         // "*.example.com" wildcard → hit
            ])
            .into_connection();

        let loader = CertificateLoader::new(Arc::new(db), enc);

        // Call 1: "api.example.com" → exact miss → wildcard hit → cached.
        let first = loader
            .load_certificate("api.example.com")
            .await
            .expect("first load should succeed");
        assert!(
            first.is_some(),
            "api.example.com should get the wildcard cert"
        );

        // Call 2: "www.example.com" → exact cache miss → wildcard cache HIT
        // (key "*.example.com" is already present). Zero DB queries.
        let second = loader
            .load_certificate("www.example.com")
            .await
            .expect("second load should succeed");
        assert!(
            second.is_some(),
            "www.example.com should get the cached wildcard cert"
        );
    }

    // -------------------------------------------------------------------------
    // Last-known-good (LKG) fallback tests
    // -------------------------------------------------------------------------

    /// After a successful load, once the 5-minute `cert_cache` TTL expires, a
    /// subsequent DB *error* must return the stale cert from `last_known_good`
    /// rather than failing the TLS handshake.
    ///
    /// This is the primary regression test for the fix introduced to guard against
    /// Postgres-outage-induced TLS handshake failures.
    ///
    /// Queue layout:
    ///  - Result 1: valid cert row (primes the cache on the first call)
    ///  - Error  2: simulated DB error (returned when cert_cache has expired)
    #[tokio::test]
    async fn test_stale_cert_served_on_db_error_after_cache_expiry() {
        let enc = test_enc();
        let (cert_pem, enc_key) = make_test_cert("example.com", &enc);
        let model = domain_model("example.com", &cert_pem, &enc_key);

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![model]]) // call 1: cert found, cached
            .append_query_errors(vec![sea_orm::DbErr::Custom(
                "simulated postgres outage".to_string(),
            )]) // call 2: DB error after cert_cache expiry
            .into_connection();

        // Short cert TTL (1 ms) so we can expire it in the test. Negative TTL is
        // irrelevant here (we never go negative), but keep it reasonable.
        let loader = CertificateLoader::new_with_ttls(
            Arc::new(db),
            enc,
            Duration::from_millis(1), // cert_ttl: expires quickly
            Duration::from_secs(30),  // negative_ttl: irrelevant
        );

        // First call: cache miss → DB returns cert → populate cert_cache + last_known_good.
        let first = loader
            .load_certificate("example.com")
            .await
            .expect("first load should succeed");
        assert!(first.is_some(), "first call must return a cert");

        // Let the cert_cache entry expire (cert_ttl = 1 ms).
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Second call: cert_cache miss (expired) → DB errors → last_known_good hit →
        // must return the stale cert rather than propagating the DB error.
        let second = loader
            .load_certificate("example.com")
            .await
            .expect("second call must return Ok even though DB errored");
        assert!(
            second.is_some(),
            "stale last-known-good cert must be served when DB errors after cert_cache expiry"
        );
    }

    /// A brand-new SNI that has never been successfully cached before must still
    /// propagate a DB error (nothing to fall back to).
    ///
    /// Confirming that the LKG fallback does not silently swallow errors for
    /// domains that have never been seen.
    #[tokio::test]
    async fn test_db_error_with_no_lkg_propagates_error() {
        let enc = test_enc();

        // Two DB errors: one for the exact lookup, one for the wildcard lookup.
        // (The exact-match call will error first and propagate immediately.)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors(vec![sea_orm::DbErr::Custom(
                "simulated postgres outage on brand-new SNI".to_string(),
            )])
            .into_connection();

        let loader = CertificateLoader::new(Arc::new(db), enc);

        // No prior successful load → no last_known_good entry → error propagates.
        let result = loader.load_certificate("brandnew.example.com").await;
        assert!(
            result.is_err(),
            "DB error for an uncached SNI must propagate as an error (no LKG to fall back to)"
        );
    }

    /// A genuine "no matching domain" DB response (zero rows, no error) must still
    /// populate the negative cache and return `Ok(None)`.
    ///
    /// This is a regression guard: the LKG error-handling path must not interfere
    /// with the normal zero-row (success) path.
    #[tokio::test]
    async fn test_genuine_no_cert_row_still_negative_caches_and_returns_none() {
        let enc = test_enc();

        // Three empty results: exact, wildcard, base-name wildcard → genuine
        // "no cert" response.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(), // exact lookup → no row
                Vec::<domains::Model>::new(), // wildcard lookup → no row
                Vec::<domains::Model>::new(), // base-name wildcard lookup → no row
            ])
            .append_query_results([Vec::<dns_managed_record_states::Model>::new()])
            .into_connection();

        let loader = CertificateLoader::new(Arc::new(db), enc);

        // Must return Ok(None), not Err, when DB succeeds with zero rows.
        let result = loader
            .load_certificate("missing.example.com")
            .await
            .expect("zero-row DB response must return Ok, not Err");
        assert!(
            result.is_none(),
            "zero-row DB response must return None (negative cache path)"
        );

        // A second call must hit the negative cache (no further DB queries).
        // MockDatabase queue is empty — any DB access would panic here.
        let result2 = loader
            .load_certificate("missing.example.com")
            .await
            .expect("negative cache hit must return Ok");
        assert!(
            result2.is_none(),
            "second call must return None from negative cache"
        );
    }

    /// Exact-match cache entries and wildcard-match cache entries use distinct keys
    /// and do not interfere with each other.
    ///
    /// Scenario:
    ///   - "api.example.com" has its own cert (exact match, cached under "api.example.com").
    ///   - "*.example.com" has a different cert (cached under "*.example.com").
    ///   - Looking up "api.example.com" returns the exact cert, not the wildcard.
    ///   - Looking up "www.example.com" returns the wildcard cert.
    #[tokio::test]
    async fn test_exact_and_wildcard_keys_do_not_interfere() {
        let enc = test_enc();
        let (exact_cert_pem, exact_enc_key) = make_test_cert("api.example.com", &enc);
        let (wildcard_cert_pem, wildcard_enc_key) = make_test_cert("*.example.com", &enc);

        let exact_model = domain_model("api.example.com", &exact_cert_pem, &exact_enc_key);
        let wildcard_model = domain_model("*.example.com", &wildcard_cert_pem, &wildcard_enc_key);

        // Lookups:
        //  "api.example.com" (call 1): exact hit → 1 query.
        //  "www.example.com" (call 2): exact miss + wildcard hit → 2 queries.
        //  "api.example.com" (call 3): exact cache hit → 0 queries.
        //  "www.example.com" (call 4): wildcard cache hit → 0 queries.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                vec![exact_model],            // call 1: "api.example.com" exact → hit
                Vec::<domains::Model>::new(), // call 2: "www.example.com" exact → miss
                vec![wildcard_model],         // call 2: "*.example.com" wildcard → hit
            ])
            .into_connection();

        let loader = CertificateLoader::new(Arc::new(db), enc);

        // Call 1: exact hit for "api.example.com".
        let res1 = loader.load_certificate("api.example.com").await.unwrap();
        assert!(res1.is_some(), "api.example.com should get its exact cert");
        let (exact_certs, _) = res1.unwrap();

        // Call 2: exact miss, wildcard hit for "www.example.com".
        let res2 = loader.load_certificate("www.example.com").await.unwrap();
        assert!(
            res2.is_some(),
            "www.example.com should get the wildcard cert"
        );
        let (wildcard_certs, _) = res2.unwrap();

        // The two certs must be distinct (different keys were generated).
        assert_ne!(
            exact_certs[0].as_ref(),
            wildcard_certs[0].as_ref(),
            "exact and wildcard certs must be different"
        );

        // Call 3: exact cache hit for "api.example.com" (no DB).
        let res3 = loader.load_certificate("api.example.com").await.unwrap();
        assert!(res3.is_some());

        // Call 4: wildcard cache hit for "www.example.com" (no DB).
        let res4 = loader.load_certificate("www.example.com").await.unwrap();
        assert!(res4.is_some());
    }

    /// A certificate for `names`, with its encrypted key, as the ACME flow
    /// stores it.
    fn make_multi_name_cert(
        names: &[&str],
        enc: &temps_core::EncryptionService,
    ) -> (String, String) {
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
        .expect("rcgen should generate a test certificate");
        let encrypted_key = enc
            .encrypt_string(&signing_key.serialize_pem())
            .expect("encrypt test key");
        (cert.pem(), encrypted_key)
    }

    /// #2407: Temps orders `*.example.com` with `example.com` as a second name,
    /// so the apex is served from that row without a certificate of its own,
    /// and later handshakes are answered from the cache.
    #[tokio::test]
    async fn an_apex_is_served_from_the_wildcard_certificate_that_lists_it() {
        let enc = test_enc();
        let (pem, key) = make_multi_name_cert(&["*.example.com", "example.com"], &enc);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(),                    // exact "example.com"
                Vec::<domains::Model>::new(),                    // wildcard "*.com"
                vec![domain_model("*.example.com", &pem, &key)], // base-name wildcard
            ])
            .into_connection();
        let loader = CertificateLoader::new(Arc::new(db), enc);

        let (chain, _) = loader
            .load_certificate("example.com")
            .await
            .expect("lookup succeeds")
            .expect("the wildcard certificate serves its base name");
        assert!(temps_core::certificate_names::der_lists_dns_name(
            chain[0].as_ref(),
            "example.com"
        ));
        // Cached under the apex: the queue is empty, so a DB call would panic.
        assert!(loader
            .load_certificate("example.com")
            .await
            .expect("cache hit")
            .is_some());
    }

    /// A base-name certificate is kept in last-known-good under the apex, so
    /// when the exact lookup finds no row and the `*.com`-style wildcard
    /// lookup fails, the apex is still served from it.
    #[tokio::test]
    async fn an_apex_keeps_its_base_name_certificate_when_the_wildcard_lookup_fails() {
        let enc = test_enc();
        let (pem, key) = make_multi_name_cert(&["*.example.com", "example.com"], &enc);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                vec![domain_model("*.example.com", &pem, &key)],
            ])
            // After the cache expires: no exact row, then the wildcard lookup fails.
            .append_query_results(vec![Vec::<domains::Model>::new()])
            .append_query_errors(vec![sea_orm::DbErr::Custom(
                "simulated outage on the wildcard lookup".to_string(),
            )])
            .into_connection();
        let loader = CertificateLoader::new_with_ttls(
            Arc::new(db),
            enc,
            Duration::from_millis(1),
            Duration::from_secs(30),
        );
        assert!(loader
            .load_certificate("example.com")
            .await
            .expect("first load")
            .is_some());
        tokio::time::sleep(Duration::from_millis(10)).await;

        let served = loader
            .load_certificate("example.com")
            .await
            .expect("the apex's last-known-good certificate answers")
            .expect("a certificate");
        assert!(temps_core::certificate_names::der_lists_dns_name(
            served.0[0].as_ref(),
            "example.com"
        ));
    }

    /// An imported wildcard certificate that does not list its base name is
    /// never served for it: the handshake would fail the client's name check.
    #[tokio::test]
    async fn an_apex_is_not_served_from_a_wildcard_certificate_that_omits_it() {
        let enc = test_enc();
        let (pem, key) = make_multi_name_cert(&["*.example.com"], &enc);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                vec![domain_model("*.example.com", &pem, &key)],
            ])
            .append_query_results([Vec::<dns_managed_record_states::Model>::new()])
            .into_connection();
        let loader = CertificateLoader::new(Arc::new(db), enc);

        assert!(loader
            .load_certificate("example.com")
            .await
            .expect("lookup succeeds")
            .is_none());
    }

    /// A row named exactly like the host still wins: the base-name wildcard is
    /// not even read.
    #[tokio::test]
    async fn an_exact_row_wins_over_the_base_name_wildcard() {
        let enc = test_enc();
        let (pem, key) = make_test_cert("example.com", &enc);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![domain_model("example.com", &pem, &key)]])
            .into_connection();
        let loader = CertificateLoader::new(Arc::new(db), enc);

        let (chain, _) = loader
            .load_certificate("example.com")
            .await
            .expect("lookup succeeds")
            .expect("exact certificate");
        let expected = rustls_pemfile::certs(&mut BufReader::new(pem.as_bytes()))
            .next()
            .expect("one certificate")
            .expect("parse certificate");
        assert_eq!(chain[0].as_ref(), expected.as_ref());
    }

    /// A renewed or newly issued wildcard must reach the apex it serves, and
    /// an apex that had no certificate must not stay negatively cached.
    #[tokio::test]
    async fn invalidating_a_wildcard_also_drops_its_base_name() {
        let enc = test_enc();
        let (pem, key) = make_multi_name_cert(&["*.example.com", "example.com"], &enc);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // Call 1: nothing stored yet → negative cache.
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
            ])
            .append_query_results([Vec::<dns_managed_record_states::Model>::new()])
            // Call 2, after the wildcard is issued and invalidated.
            .append_query_results(vec![
                Vec::<domains::Model>::new(),
                Vec::<domains::Model>::new(),
                vec![domain_model("*.example.com", &pem, &key)],
            ])
            .into_connection();
        let loader = CertificateLoader::new(Arc::new(db), enc);

        assert!(loader
            .load_certificate("example.com")
            .await
            .unwrap()
            .is_none());
        loader.invalidate("*.example.com").await;
        assert!(loader
            .load_certificate("example.com")
            .await
            .unwrap()
            .is_some());
    }
}
