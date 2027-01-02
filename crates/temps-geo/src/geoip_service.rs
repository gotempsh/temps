// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use arc_swap::ArcSwapOption;
use maxminddb::geoip2;
use maxminddb::Mmap;
use rand::prelude::IndexedRandom;
use serde::Serialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use thiserror::Error;
use tracing::{debug, info, warn};

#[derive(Debug, Serialize, Clone, Default)]
pub struct GeoLocation {
    pub country: Option<String>,
    pub country_code: Option<String>,
    /// Two-letter continent code (`EU`, `NA`, ...). Not stored with the IP
    /// row; filled only by a live database lookup.
    pub continent_code: Option<String>,
    pub city: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub region: Option<String>,
    pub timezone: Option<String>,
    pub is_eu: bool,
    /// The organization that owns the ASN this IP belongs to (e.g. "Hetzner Online GmbH").
    /// `None` when the ASN database isn't available or the ASN has no organization on file.
    pub asn_org: Option<String>,
    /// The autonomous system number this IP is announced from (e.g. 24940 for
    /// Hetzner). `None` when the ASN database isn't available or has no entry.
    pub asn_number: Option<u32>,
    /// Best-effort classification: is this IP announced by a known hosting/cloud/VPS
    /// network? Datacenter IPs are almost never real end-user visitors, so this flags
    /// traffic (often scrapers spoofing a real browser user-agent) that the
    /// user-agent-based bot detector in temps-analytics-events can't catch. Decided
    /// by [`classify_hosting`]. `None` when the ASN database isn't available (can't
    /// tell either way).
    pub is_hosting_provider: Option<bool>,
}

/// Version of the [`classify_hosting`] rules. Stored on every
/// `ip_geolocations` row the rules were applied to, so a row classified by an
/// older version (or before the ASN database was available at all) is
/// re-resolved on its next lookup instead of keeping a stale verdict until the
/// generic staleness window expires. Bump it whenever [`DATACENTER_ASNS`],
/// [`PRIVACY_RELAY_ASNS`], [`VPN_EGRESS_ASNS`] or [`HOSTING_ORG_PATTERNS`]
/// change.
pub const HOSTING_CLASSIFIER_VERSION: i16 = 1;

/// Autonomous systems operated by cloud, hosting and VPS providers whose
/// organization name carries no keyword [`HOSTING_ORG_PATTERNS`] could match
/// (Tencent's ASN org is a street address, Alibaba's and Google Cloud's are
/// plain company names), plus the largest providers for good measure. Matched
/// by number, so a renamed organization cannot slip through.
///
/// Deliberately limited to networks that sell compute. Google's and
/// Microsoft's *corporate/consumer* ASNs are not listed for that reason;
/// Google Cloud (396982) and Azure (8075) are, accepting that some corporate
/// egress shares them.
const DATACENTER_ASNS: &[u32] = &[
    // Amazon Web Services
    16509, 14618, 8987, 7224, 214101, //
    // Google Cloud
    396982, 214609, 214611, //
    // Microsoft Azure
    8075, //
    // Oracle Cloud
    31898, //
    // IBM Cloud
    36351, //
    // Alibaba Cloud
    45102, 37963, 24429, 134963, 203513, //
    // Tencent Cloud
    132203, 45090, 133478, 137876, //
    // Huawei Cloud
    136907, 55990, 131444, //
    // ByteDance / TikTok / BytePlus / Volcano Engine
    396986, 138699, 137718, 150436, //
    // Baidu
    38365, 55967, //
    // Kingsoft Cloud, UCloud
    59019, 135377, //
    // DigitalOcean
    14061, 46652, 393406, //
    // Akamai Connected Cloud (Linode)
    63949, //
    // Vultr (The Constant Company)
    20473, //
    // OVHcloud
    16276, 35540, //
    // Hetzner
    24940, 213230, //
    // Scaleway
    12876, //
    // Contabo
    51167, //
    // Leaseweb
    60781, 28753, 30633, //
    // Hostinger
    47583, //
    // Psychz, HostPapa (ColoCrossing), Sharktech
    40676, 36352, 46844, //
    // G-Core Labs
    199524, //
    // Fly.io, Render, Railway
    40509, 397273, 400940, //
];

/// Autonomous systems that carry privacy relays real people browse through
/// (iCloud Private Relay egresses via Cloudflare, Akamai and Fastly; WARP via
/// Cloudflare). They also host compute, but treating them as datacenters would
/// silently drop a large share of real Safari and mobile visitors, so they are
/// never classified as hosting -- the same trade-off other privacy-focused
/// analytics tools make by keeping VPN and relay traffic.
const PRIVACY_RELAY_ASNS: &[u32] = &[
    13335,  // Cloudflare (iCloud Private Relay, WARP)
    209242, // Cloudflare London (WARP)
    36183,  // Akamai (iCloud Private Relay)
    20940,  // Akamai International
    54113,  // Fastly (iCloud Private Relay)
];

/// Hosting networks that consumer VPN services rent most of their exit
/// servers from. A large share of their web traffic is real people on a
/// commercial VPN, and datacenter exclusion is on by default, so they are
/// never classified as hosting: a project that wants them out adds a network
/// filter instead. (Clouvider's name would otherwise match the `"cloud"`
/// pattern.)
const VPN_EGRESS_ASNS: &[u32] = &[
    9009,  // M247
    60068, // Datacamp / CDN77
    62240, // Clouvider
    21859, // Zenlayer
];

/// Organization-name counterpart of [`PRIVACY_RELAY_ASNS`]: Cloudflare
/// announces from a dozen regional ASNs, and every one of them would otherwise
/// match the `"cloud"` hosting pattern.
const PRIVACY_RELAY_ORG_PATTERNS: &[&str] = &["cloudflare"];

/// Decide whether an ASN belongs to a hosting/cloud/VPS provider.
///
/// Order matters: the privacy-relay and VPN-egress allowlists win over
/// everything, the curated ASN list is checked next, and the
/// organization-name heuristic is only a fallback for networks the list
/// doesn't know about.
pub fn classify_hosting(asn_number: Option<u32>, asn_org: Option<&str>) -> bool {
    if asn_number.is_some_and(|number| {
        PRIVACY_RELAY_ASNS.contains(&number) || VPN_EGRESS_ASNS.contains(&number)
    }) {
        return false;
    }
    let org_lower = asn_org.map(|org| org.trim().to_lowercase());
    if let Some(org) = org_lower.as_deref() {
        if PRIVACY_RELAY_ORG_PATTERNS
            .iter()
            .any(|pat| org.contains(pat))
        {
            return false;
        }
    }
    if asn_number.is_some_and(|number| DATACENTER_ASNS.contains(&number)) {
        return true;
    }
    asn_org.map(is_hosting_org).unwrap_or(false)
}

/// Result of an ASN lookup for one IP. All `None` means "unknown" (no ASN
/// database, or the lookup failed).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct AsnLookup {
    org: Option<String>,
    number: Option<u32>,
    is_hosting_provider: Option<bool>,
}

/// Substring patterns (lowercased) matched against an ASN organization name to
/// flag traffic originating from hosting/cloud/VPS providers rather than
/// residential or mobile ISPs. Best-effort: a legitimate visitor tunneling
/// through a corporate VPN hosted on one of these providers would also match,
/// so this is a signal for the live-visitors view, not a hard security boundary.
const HOSTING_ORG_PATTERNS: &[&str] = &[
    "hosting",
    "vps",
    "datacenter",
    "data center",
    "colocation",
    "cloud",
    "server",
    "amazon",
    "aws",
    "google cloud",
    "microsoft azure",
    "digitalocean",
    "linode",
    "vultr",
    "ovh",
    "hetzner",
    "leaseweb",
    "scaleway",
    "contabo",
    "packet",
    "equinix",
    "choopa",
    "he.net",
    "hurricane electric",
    "subnet digital",
    "americancloud",
];

/// Detect whether an ASN organization name belongs to a known hosting/cloud/VPS
/// provider. Returns `false` for an empty name rather than matching everything.
fn is_hosting_org(org: &str) -> bool {
    let trimmed = org.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    HOSTING_ORG_PATTERNS.iter().any(|pat| lower.contains(pat))
}

/// Whether `ip` can be in a GeoIP database: a globally routable address.
///
/// Reuses the SSRF classification in `temps_core::url_validation`, with one
/// exception: MaxMind aliases the 6to4 (`2002::/16`) and Teredo
/// (`2001::/32`) prefixes to its IPv4 tree, so those are still looked up even
/// though they are not valid outbound destinations.
pub fn is_geolocatable(ip: IpAddr) -> bool {
    use temps_core::url_validation::{validate_ipv4, validate_ipv6};
    match ip {
        IpAddr::V4(v4) => validate_ipv4(&v4).is_ok(),
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            let aliased_to_ipv4 =
                segments[0] == 0x2002 || (segments[0] == 0x2001 && segments[1] == 0);
            aliased_to_ipv4 || validate_ipv6(&v6).is_ok()
        }
    }
}

#[derive(Error, Debug)]
pub enum GeoIpError {
    #[error("Failed to open MaxMind database: {0}")]
    DatabaseError(#[from] maxminddb::MaxMindDbError),
    #[error("IP address not found in database")]
    NotFound(String),
    /// No city database is loaded: the file was missing at startup and nothing
    /// has provided it since. Geolocation is degraded rather than broken, and
    /// the file watcher loads the database as soon as the file appears.
    #[error(
        "No GeoLite2 city database is loaded, so {ip} cannot be geolocated. Add a MaxMind \
         license key in the geolocation settings, or copy GeoLite2-City.mmdb into the data \
         directory"
    )]
    DatabaseNotLoaded { ip: IpAddr },
    /// A private, loopback, link-local, CGNAT, documentation or other
    /// special-use address. No GeoIP database can place it, so it is
    /// answered without a lookup. Expected for traffic from a container
    /// bridge network or a LAN; not a failure.
    #[error("{0} is not a public address and cannot be geolocated")]
    NonGlobalAddress(IpAddr),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Other error: {0}")]
    Other(String),
    /// The download endpoint for `db_source` could not be built. `reason` never
    /// carries the license key -- see `refresh::geo_db_source_url`.
    #[error("Invalid geo database download URL for source '{db_source}': {reason}")]
    InvalidSourceUrl {
        db_source: &'static str,
        reason: String,
    },
    /// Transport or HTTP-status failure. Messages are built from
    /// `reqwest::Error::without_url()` plus a redaction pass, so neither the
    /// query string nor the license key can reach a log or an API response.
    #[error("Geo database download from source '{db_source}' failed: {reason}")]
    DownloadFailed {
        db_source: &'static str,
        reason: String,
    },
    #[error(
        "Geo database archive from source '{db_source}' could not be extracted safely: {reason}"
    )]
    ArchiveInvalid {
        db_source: &'static str,
        reason: String,
    },
    /// The bytes arrived but are not a usable database ({reason} says why), so
    /// the currently loaded database is kept rather than replaced by a corrupt
    /// or truncated download.
    #[error(
        "Geo database downloaded from source '{db_source}' ({size_bytes} bytes) failed validation: {reason}"
    )]
    InvalidDatabase {
        db_source: &'static str,
        size_bytes: usize,
        reason: String,
    },
    /// The private server setting stopped the download. Copying the file into
    /// the data directory is the way to provide it then.
    #[error("{0}. Copy the geolocation database into the data directory instead")]
    PrivateServer(#[from] temps_core::outbound::OutboundBlocked),
    #[error("Failed to write geo database to '{path}': {reason}")]
    WriteFailed { path: String, reason: String },
    #[error("Failed to load geo database from '{path}' after refresh: {reason}")]
    ReloadFailed { path: String, reason: String },
    #[error("'{path}' holds a '{found}' database, not the expected {expected}")]
    WrongDatabaseKind {
        path: String,
        expected: &'static str,
        found: String,
    },
    #[error("Database error while accessing geo database refresh metadata: {0}")]
    Database(#[from] sea_orm::DbErr),
    /// Reading or writing `AppSettings::geo` failed. The geo refresh policy,
    /// the encrypted MaxMind key and the freshness metadata all live on the
    /// singleton settings row, so this is how a settings outage surfaces here.
    #[error("Failed to access the geolocation settings: {0}")]
    Settings(#[from] temps_config::ConfigServiceError),
    /// The MaxMind license key could not be encrypted on write or decrypted on
    /// read. Never carries key material -- see `temps_config::GeoSettingsError`.
    #[error("{0}")]
    LicenseKey(#[from] temps_config::GeoSettingsError),
}

impl GeoIpError {
    /// An address the database has no data for: expected for private
    /// addresses and for public ones MaxMind does not cover. Callers log
    /// these at DEBUG; anything else is a real failure.
    pub fn is_expected_miss(&self) -> bool {
        matches!(self, Self::NonGlobalAddress(_) | Self::NotFound(_))
    }
}

/// Sample cities for mock geolocation data
#[derive(Clone)]
struct MockCity {
    city: &'static str,
    region: &'static str,
    country: &'static str,
    country_code: &'static str,
    latitude: f64,
    longitude: f64,
    timezone: &'static str,
    is_eu: bool,
}

const MOCK_CITIES: &[MockCity] = &[
    MockCity {
        city: "New York",
        region: "New York",
        country: "United States",
        country_code: "US",
        latitude: 40.7128,
        longitude: -74.0060,
        timezone: "America/New_York",
        is_eu: false,
    },
    MockCity {
        city: "London",
        region: "England",
        country: "United Kingdom",
        country_code: "GB",
        latitude: 51.5074,
        longitude: -0.1278,
        timezone: "Europe/London",
        is_eu: false,
    },
    MockCity {
        city: "Paris",
        region: "Île-de-France",
        country: "France",
        country_code: "FR",
        latitude: 48.8566,
        longitude: 2.3522,
        timezone: "Europe/Paris",
        is_eu: true,
    },
    MockCity {
        city: "Tokyo",
        region: "Tokyo",
        country: "Japan",
        country_code: "JP",
        latitude: 35.6762,
        longitude: 139.6503,
        timezone: "Asia/Tokyo",
        is_eu: false,
    },
    MockCity {
        city: "Sydney",
        region: "New South Wales",
        country: "Australia",
        country_code: "AU",
        latitude: -33.8688,
        longitude: 151.2093,
        timezone: "Australia/Sydney",
        is_eu: false,
    },
    MockCity {
        city: "Berlin",
        region: "Berlin",
        country: "Germany",
        country_code: "DE",
        latitude: 52.5200,
        longitude: 13.4050,
        timezone: "Europe/Berlin",
        is_eu: true,
    },
    MockCity {
        city: "Toronto",
        region: "Ontario",
        country: "Canada",
        country_code: "CA",
        latitude: 43.6532,
        longitude: -79.3832,
        timezone: "America/Toronto",
        is_eu: false,
    },
    MockCity {
        city: "Singapore",
        region: "Singapore",
        country: "Singapore",
        country_code: "SG",
        latitude: 1.3521,
        longitude: 103.8198,
        timezone: "Asia/Singapore",
        is_eu: false,
    },
];

pub enum GeoIpService {
    MaxMind(Arc<MaxMindGeoIpService>),
    Mock(MockGeoIpService),
}

/// Readers already loaded in this process, keyed by the resolved City database
/// path and held weakly so the memo never outlives its last consumer.
///
/// `temps serve` builds two independent plugin registries in one process -- one
/// for the proxy (`temps_proxy::server::setup_proxy_server`) and one for the
/// console API (`start_console_api`) -- and each registers its own `GeoPlugin`.
/// Without this memo each registration calls `Reader::open_readfile`, which
/// reads the whole database into a fresh `Vec<u8>`, so a single-node instance
/// holds two full copies of GeoLite2-City.mmdb on the heap.
static LOADED_DATABASES: LazyLock<Mutex<HashMap<PathBuf, Weak<MaxMindGeoIpService>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Returns the cached value for `key`, or inserts what `load` produces.
///
/// The lock is deliberately held across `load`: the proxy and console register
/// their geo plugins concurrently, so releasing it first would let both observe
/// a miss and each read the database anyway -- the exact duplication this memo
/// exists to prevent. `load` is startup-only file I/O, never on a request path.
/// A poisoned lock only means some earlier caller panicked while loading; the
/// map itself is still a consistent cache, so recover it rather than propagate.
fn get_or_load<T, F>(
    cache: &Mutex<HashMap<PathBuf, Weak<T>>>,
    key: PathBuf,
    load: F,
) -> Result<Arc<T>, GeoIpError>
where
    F: FnOnce() -> Result<T, GeoIpError>,
{
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = cache.get(&key).and_then(Weak::upgrade) {
        return Ok(existing);
    }
    let loaded = Arc::new(load()?);
    cache.insert(key, Arc::downgrade(&loaded));
    Ok(loaded)
}

/// Resolves an mmdb filename the same way `validate_geolite2_database`
/// (temps-cli's serve startup check) does: current working directory first,
/// falling back to `TEMPS_DATA_DIR` if the CWD candidate doesn't exist. The
/// two resolution orders must stay in sync -- when they diverged (this
/// function previously only checked CWD), `temps serve` could pass its own
/// startup validation (which checks + downloads to `TEMPS_DATA_DIR`) and
/// then fail to actually open the database here, because a process whose
/// working directory isn't its data directory (e.g. any Docker/systemd
/// deployment that doesn't `cd` into `TEMPS_DATA_DIR` before running) would
/// have downloaded the file to `TEMPS_DATA_DIR` but only ever looked in CWD.
#[allow(
    clippy::disallowed_methods,
    reason = "bootstrap: TEMPS_DATA_DIR locates the data directory before any database exists \
              (CLAUDE.md bootstrap exception)"
)]
pub fn resolve_mmdb_path(filename: &str) -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    let data_dir = std::env::var_os("TEMPS_DATA_DIR").map(std::path::PathBuf::from);
    resolve_mmdb_path_from(filename, &cwd, data_dir.as_deref())
}

fn resolve_mmdb_path_from(
    filename: &str,
    cwd: &std::path::Path,
    data_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
    let cwd_path = cwd.join(filename);
    if cwd_path.exists() {
        return cwd_path;
    }

    // When neither file exists yet, prefer the configured data directory:
    // startup downloads there. Returning the absent CWD candidate would make
    // the plugin wait loop watch a path that can never receive the download.
    data_dir.map(|path| path.join(filename)).unwrap_or(cwd_path)
}

/// Open an `.mmdb` database as a read-only memory map.
///
/// Backing store for a MaxMind reader.
///
/// Normally a read-only mapping of a *private* copy of the database (see
/// [`open_mmdb`]); falls back to the database read into the heap when a
/// private copy cannot be made, so a read-only data directory still works.
pub enum MmdbSource {
    Mapped(Mmap),
    Owned(Vec<u8>),
}

impl AsRef<[u8]> for MmdbSource {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Mapped(mapping) => mapping.as_ref(),
            Self::Owned(bytes) => bytes.as_slice(),
        }
    }
}

/// Copy `path` into an anonymous temporary file and map that.
///
/// # Safety
///
/// `Mmap::map` is unsafe because a mapped file modified *in place* under the
/// process yields torn reads or `SIGBUS`. These databases are operator-managed:
/// the setup flow tells operators to `cp` the file into the data directory, and
/// `docker-compose.yml` shows them bind-mounted from the host. A `cp` over an
/// existing destination truncates and rewrites that inode, so mapping the
/// operator's file directly would let a routine database refresh crash a running
/// server.
///
/// `tempfile_in` creates a file with no name in the filesystem, so nothing
/// outside this process can reach the inode this maps. The copy costs one pass
/// over the file at startup and the space is released when the reader drops.
fn private_mapping(path: &std::path::Path) -> std::io::Result<Mmap> {
    use std::io::Write;

    let mut source = std::fs::File::open(path)?;
    // Alongside the database, not `std::env::temp_dir()`, which is a tmpfs on
    // many hosts -- that would put the copy straight back into RAM and undo the
    // point of mapping it.
    let directory = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut copy = tempfile::tempfile_in(directory)?;
    std::io::copy(&mut source, &mut copy)?;
    copy.flush()?;

    // SAFETY: `copy` is an anonymous inode with no directory entry, so no other
    // process can truncate or rewrite it, and this process only reads it.
    unsafe { Mmap::map(&copy) }
}

/// Open a MaxMind database, mapping a private copy when possible.
///
/// The GeoLite2 City database is ~58 MB and the ASN database ~10 MB.
/// `Reader::open_readfile` reads both into `Vec<u8>`, i.e. ~70 MB of anonymous
/// heap (`RssAnon`) that the kernel can only reclaim through swap. A mapping
/// puts those pages in `RssFile` (clean page cache) instead, which the kernel
/// evicts and re-faults on demand -- the working set of a lookup is a handful
/// of pages along one search tree path, so resident usage tracks traffic rather
/// than file size.
///
/// Falls back to reading into the heap if the private copy cannot be made, for
/// example when the data directory is mounted read-only. That is the previous
/// behaviour, so the fallback is a footprint regression and never a failure.
fn open_mmdb(
    path: &std::path::Path,
) -> Result<maxminddb::Reader<MmdbSource>, maxminddb::MaxMindDbError> {
    match private_mapping(path) {
        Ok(mapping) => maxminddb::Reader::from_source(MmdbSource::Mapped(mapping)),
        Err(e) => {
            // Only reachable if the database itself is unreadable (reported by
            // the caller with the path) or the directory is not writable.
            if path.exists() {
                warn!(
                    "Could not stage a private copy of '{}' ({}); reading it into memory instead",
                    path.display(),
                    e
                );
            }
            maxminddb::Reader::from_source(MmdbSource::Owned(std::fs::read(path)?))
        }
    }
}

/// Refuse a readable database of the wrong kind. Opening a file only proves it is
/// an `.mmdb`: a City file saved under the ASN name would load, decode to empty
/// records and classify every address as "not hosting".
fn ensure_database_kind(
    kind: crate::refresh::GeoDatabaseKind,
    path: &std::path::Path,
    reader: &maxminddb::Reader<MmdbSource>,
) -> Result<(), GeoIpError> {
    let database_type = &reader.metadata().database_type;
    if kind.accepts_database_type(database_type) {
        return Ok(());
    }
    Err(GeoIpError::WrongDatabaseKind {
        path: path.display().to_string(),
        expected: kind.filename(),
        found: database_type.clone(),
    })
}

/// Whether `TEMPS_GEO_MOCK=true` asks for the in-memory mock geolocation
/// service instead of the MaxMind database.
///
/// Deliberately an environment variable and never a setting: it is a
/// development/test toggle (local `temps serve` without a GeoLite2 download,
/// and the `temps-proxy` test suites, which set it before calling
/// [`GeoIpService::new`]). Making it an admin-editable setting would let a
/// production instance silently geolocate every visitor to fake data. Code
/// that wants a mock should construct `GeoIpService::Mock(MockGeoIpService::new())`
/// directly.
#[allow(
    clippy::disallowed_methods,
    reason = "development/test-only toggle that must never be a runtime setting; see doc comment"
)]
pub fn geo_mock_requested() -> bool {
    parse_geo_mock_flag(std::env::var("TEMPS_GEO_MOCK").ok().as_deref())
}

fn parse_geo_mock_flag(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

impl GeoIpService {
    pub fn new() -> Result<Self, GeoIpError> {
        // Check if we should use mock service for local development
        if geo_mock_requested() {
            info!("Using mock GeoIP service for local development");
            return Ok(Self::Mock(MockGeoIpService::new()));
        }

        let db_path = resolve_mmdb_path("GeoLite2-City.mmdb");
        let service = get_or_load(&LOADED_DATABASES, db_path.clone(), || {
            let asn_db_path = resolve_mmdb_path("GeoLite2-ASN.mmdb");
            MaxMindGeoIpService::load(&db_path, &asn_db_path)
        })?;

        Ok(Self::MaxMind(service))
    }

    /// Load a city database from an explicit path into a reader of its own,
    /// bypassing the process-wide [`LOADED_DATABASES`] memo.
    ///
    /// Test-only: it exists to reproduce the split-role topology (ADR-017),
    /// where `temps proxy` and `temps serve --role=console` are separate OS
    /// processes and therefore hold two independent `ArcSwap`s over the same
    /// file. Inside one test process the memo would hand both sides the same
    /// reader and hide exactly the propagation bug being tested.
    #[cfg(test)]
    pub(crate) fn from_city_db_path(path: &std::path::Path) -> Result<Self, GeoIpError> {
        let reader = open_mmdb(path).map_err(|e| GeoIpError::ReloadFailed {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        Ok(Self::MaxMind(Arc::new(MaxMindGeoIpService {
            reader: ArcSwapOption::from_pointee(reader),
            asn_reader: ArcSwapOption::empty(),
            databases_arrived: std::sync::atomic::AtomicU64::new(0),
            expected_until: std::time::Instant::now(),
        })))
    }

    /// A service over the databases at these paths, outside the process-wide
    /// memo. A city database that is missing is expected to arrive until
    /// `expected_until`; see [`Self::location_pending_for`].
    pub fn open(
        city_db_path: &std::path::Path,
        asn_db_path: &std::path::Path,
        expected_until: std::time::Instant,
    ) -> Result<Self, GeoIpError> {
        let mut service = MaxMindGeoIpService::load(city_db_path, asn_db_path)?;
        if service.reader.load().is_none() {
            service.expected_until = expected_until;
        }
        Ok(Self::MaxMind(Arc::new(service)))
    }

    /// Whether the location of `ip` is unknown only because the city database
    /// is still expected: this process started a moment ago without the file,
    /// and the download may be about to deliver it.
    ///
    /// Temps serves during that time, so whoever allows or refuses by location
    /// must not treat the address as being nowhere yet: a rule that refuses a
    /// country would let it in. `false` once a database is loaded, once
    /// [`crate::refresh::startup_download_deadline`] has passed (then
    /// geolocation is simply not available), for an address no database can
    /// place, and in mock mode.
    pub fn location_pending_for(&self, ip: IpAddr) -> bool {
        match self {
            Self::MaxMind(service) => service.location_pending_for(ip),
            Self::Mock(_) => false,
        }
    }

    /// Whether the network of `ip` (its AS number, and whether it is a hosting
    /// provider) is unknown only because the ASN database is still expected.
    ///
    /// The startup download fetches it after the city database, so it can be
    /// missing for a moment when [`Self::location_pending_for`] no longer is. A
    /// process that started with a city database and no ASN database runs
    /// without one on purpose or has for long, so nothing is expected then.
    pub fn network_pending_for(&self, ip: IpAddr) -> bool {
        match self {
            Self::MaxMind(service) => service.network_pending_for(ip),
            Self::Mock(_) => false,
        }
    }

    pub async fn geolocate(&self, ip: IpAddr) -> Result<GeoLocation, GeoIpError> {
        match self {
            Self::MaxMind(service) => service.geolocate(ip).await,
            Self::Mock(service) => service.geolocate(ip).await,
        }
    }

    /// Replace the loaded city database with the one at `path`, without a
    /// process restart. Callers must have validated `path` already parses (the
    /// refresh path does, before it ever writes the file) -- a failure here
    /// leaves the previously loaded database in place.
    pub fn refresh_from_path(&self, path: &std::path::Path) -> Result<u64, GeoIpError> {
        match self {
            Self::MaxMind(service) => {
                let reader = open_mmdb(path).map_err(|e| GeoIpError::ReloadFailed {
                    path: path.display().to_string(),
                    reason: e.to_string(),
                })?;
                let build_epoch = reader.metadata().build_epoch;
                service.refresh(reader);
                Ok(build_epoch)
            }
            // Mock mode never reads the filesystem, so there is nothing to
            // swap; report the absence rather than pretending a refresh landed.
            Self::Mock(_) => Err(GeoIpError::ReloadFailed {
                path: path.display().to_string(),
                reason: "mock geo service is enabled (TEMPS_GEO_MOCK); no database is loaded"
                    .to_string(),
            }),
        }
    }

    /// Reload the city database from `path`, but only when the file holds a
    /// different build than the one currently loaded.
    ///
    /// Returns the new `build_epoch` when a swap happened, and `None` when the
    /// file turned out to hold the build already in memory (a touched file, or
    /// a write of identical bytes). This is what the file watcher uses: it
    /// notices *that* the file changed from `stat` alone, which cannot tell
    /// whether the content is actually a newer database, and a blind swap would
    /// log a refresh and drop a perfectly good reader on every `touch`.
    pub fn refresh_from_path_if_changed(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<u64>, GeoIpError> {
        match self {
            Self::MaxMind(service) => {
                let reader = open_mmdb(path).map_err(|e| GeoIpError::ReloadFailed {
                    path: path.display().to_string(),
                    reason: e.to_string(),
                })?;
                ensure_database_kind(crate::refresh::GeoDatabaseKind::City, path, &reader)?;
                let build_epoch = reader.metadata().build_epoch;
                if service.build_epoch() == Some(build_epoch) {
                    return Ok(None);
                }
                service.refresh(reader);
                Ok(Some(build_epoch))
            }
            Self::Mock(_) => Err(GeoIpError::ReloadFailed {
                path: path.display().to_string(),
                reason: "mock geo service is enabled (TEMPS_GEO_MOCK); no database is loaded"
                    .to_string(),
            }),
        }
    }

    /// Reload the ASN database from `path`, but only when the file holds a
    /// different build than the one loaded. Returns the new `build_epoch` when a
    /// swap happened. See [`Self::refresh_from_path_if_changed`].
    pub fn refresh_asn_from_path_if_changed(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<u64>, GeoIpError> {
        match self {
            Self::MaxMind(service) => {
                let reader = open_mmdb(path).map_err(|e| GeoIpError::ReloadFailed {
                    path: path.display().to_string(),
                    reason: e.to_string(),
                })?;
                ensure_database_kind(crate::refresh::GeoDatabaseKind::Asn, path, &reader)?;
                let build_epoch = reader.metadata().build_epoch;
                if service.asn_build_epoch() == Some(build_epoch) {
                    return Ok(None);
                }
                service.refresh_asn(reader);
                Ok(Some(build_epoch))
            }
            Self::Mock(_) => Err(GeoIpError::ReloadFailed {
                path: path.display().to_string(),
                reason: "mock geo service is enabled (TEMPS_GEO_MOCK); no database is loaded"
                    .to_string(),
            }),
        }
    }

    /// `build_epoch` of the currently loaded city database, i.e. when MaxMind
    /// built the data being served right now. `None` in mock mode and while no
    /// city database is loaded.
    pub fn build_epoch(&self) -> Option<u64> {
        match self {
            Self::MaxMind(service) => service.build_epoch(),
            Self::Mock(_) => None,
        }
    }

    /// How many databases have become available since this service started. One
    /// atomic read, for the lookup path. Always 0 in mock mode.
    pub fn databases_arrived(&self) -> u64 {
        match self {
            Self::MaxMind(service) => service.databases_arrived(),
            Self::Mock(_) => 0,
        }
    }

    /// Whether an ASN database is loaded, i.e. whether hosting/datacenter
    /// classification is active. Always `false` in mock mode.
    pub fn has_asn_database(&self) -> bool {
        match self {
            Self::MaxMind(service) => service.has_asn_database(),
            Self::Mock(_) => false,
        }
    }

    /// `build_epoch` of the loaded ASN database. `None` when no ASN database
    /// is loaded or in mock mode.
    pub fn asn_build_epoch(&self) -> Option<u64> {
        match self {
            Self::MaxMind(service) => service.asn_build_epoch(),
            Self::Mock(_) => None,
        }
    }
}

pub struct MaxMindGeoIpService {
    /// Swapped wholesale by the scheduled refresh job. `ArcSwap` keeps lookups
    /// lock-free on the proxy hot path while letting a background task publish
    /// a newly downloaded database to every in-flight caller at once. Empty
    /// while the file is missing: a server without it still runs, and the
    /// refresh job or the file watcher fills this in when the file arrives.
    reader: ArcSwapOption<maxminddb::Reader<MmdbSource>>,
    /// Swapped by the file watcher, so a database that arrives after startup
    /// turns hosting classification on without a restart.
    asn_reader: ArcSwapOption<maxminddb::Reader<MmdbSource>>,
    /// How many times a database that was not loaded has become available. Lets
    /// a cache tell, with one atomic read, whether what it holds was resolved
    /// with less data than there is now. Replacing a loaded database does not
    /// count: its answers were complete and stay valid until they expire.
    databases_arrived: std::sync::atomic::AtomicU64,
    /// Until when the databases are expected to arrive from the startup
    /// download. Already past when the city database was there at the start. See
    /// [`GeoIpService::location_pending_for`].
    expected_until: std::time::Instant,
}

impl MaxMindGeoIpService {
    /// Open the databases at these paths. A missing city file is a degraded
    /// server, not a failed one: lookups answer
    /// [`GeoIpError::DatabaseNotLoaded`] until the file shows up. A file that is
    /// there but cannot be read is still an error, since it means something is
    /// wrong rather than not set up yet.
    pub(crate) fn load(
        db_path: &std::path::Path,
        asn_db_path: &std::path::Path,
    ) -> Result<Self, GeoIpError> {
        debug!("Loading MaxMind database from: {:?}", db_path);
        let reader = if db_path.exists() {
            Some(open_mmdb(db_path).map_err(|e| {
                GeoIpError::Other(format!(
                    "Failed to open MaxMind database at '{}': {}",
                    db_path.display(),
                    e
                ))
            })?)
        } else {
            warn!(
                path = %db_path.display(),
                "GeoLite2 city database not found; starting without geolocation. Locations stay \
                 empty until the file is provided: add a MaxMind license key in the geolocation \
                 settings, or copy GeoLite2-City.mmdb to this path. No restart is needed"
            );
            None
        };

        // ASN database is optional: hosting-provider detection degrades gracefully
        // (asn_org/is_hosting_provider stay None) rather than failing startup when
        // the operator hasn't provisioned it, same as the City database's own
        // optional-file convention in Dockerfile/docker-compose.
        let asn_reader = match open_mmdb(asn_db_path)
            .map_err(GeoIpError::from)
            .and_then(|reader| {
                ensure_database_kind(crate::refresh::GeoDatabaseKind::Asn, asn_db_path, &reader)?;
                Ok(reader)
            }) {
            Ok(reader) => {
                info!("Loaded MaxMind ASN database from: {:?}", asn_db_path);
                Some(reader)
            }
            Err(e) => {
                warn!(
                    "No usable MaxMind ASN database at '{}' ({}); hosting-provider detection \
                     stays off until the file is provided. No restart is needed",
                    asn_db_path.display(),
                    e
                );
                None
            }
        };

        let expected_until = if reader.is_none() {
            crate::refresh::startup_download_deadline()
        } else {
            std::time::Instant::now()
        };
        Ok(Self {
            reader: ArcSwapOption::new(reader.map(Arc::new)),
            asn_reader: ArcSwapOption::new(asn_reader.map(Arc::new)),
            databases_arrived: std::sync::atomic::AtomicU64::new(0),
            expected_until,
        })
    }

    /// The databases bundled with `temps-cli`, for tests in this crate that
    /// need real ASN data. `None` when they are not present (e.g. a source
    /// tarball without them), so callers can skip.
    #[cfg(test)]
    pub(crate) fn bundled_for_tests() -> Option<Self> {
        let cli_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../temps-cli");
        let city = open_mmdb(&cli_dir.join("GeoLite2-City.mmdb")).ok()?;
        let asn = open_mmdb(&cli_dir.join("GeoLite2-ASN.mmdb")).ok()?;
        Some(Self {
            reader: ArcSwapOption::from_pointee(city),
            asn_reader: ArcSwapOption::from_pointee(asn),
            databases_arrived: std::sync::atomic::AtomicU64::new(0),
            expected_until: std::time::Instant::now(),
        })
    }

    /// See [`GeoIpService::location_pending_for`]. The loaded reader is
    /// checked first, so a server with a database pays one atomic read.
    pub fn location_pending_for(&self, ip: IpAddr) -> bool {
        self.reader.load().is_none()
            && std::time::Instant::now() < self.expected_until
            && is_geolocatable(ip)
    }

    /// See [`GeoIpService::network_pending_for`].
    pub fn network_pending_for(&self, ip: IpAddr) -> bool {
        self.asn_reader.load().is_none()
            && std::time::Instant::now() < self.expected_until
            && is_geolocatable(ip)
    }

    pub async fn geolocate(&self, ip: IpAddr) -> Result<GeoLocation, GeoIpError> {
        if !is_geolocatable(ip) {
            return Err(GeoIpError::NonGlobalAddress(ip));
        }
        debug!("Geolocating IP: {}", ip);

        // One snapshot per lookup: a concurrent refresh publishes a new reader
        // without disturbing this one, which stays alive until the guard drops.
        let reader = self.reader.load();
        let Some(reader) = reader.as_ref() else {
            return Err(GeoIpError::DatabaseNotLoaded { ip });
        };
        let lookup_result = reader.lookup(ip)?;

        let city_data = lookup_result
            .decode::<geoip2::City>()
            .map_err(|e| GeoIpError::Other(format!("Failed to decode city data: {}", e)))?;
        let asn = self.lookup_asn(ip);

        // The City and ASN databases are built independently, and freshly
        // announced cloud ranges regularly show up in the ASN data before they
        // get a location. Without a city record the network is still worth
        // returning: it is what datacenter exclusion and ASN rules act on.
        let mut geo_location = match city_data {
            Some(city_data) => Self::extract_geo_location(&city_data),
            None if asn.number.is_some() => GeoLocation::default(),
            None => {
                return Err(GeoIpError::NotFound(format!(
                    "No data found for IP: {}",
                    ip
                )))
            }
        };
        geo_location.asn_org = asn.org;
        geo_location.asn_number = asn.number;
        geo_location.is_hosting_provider = asn.is_hosting_provider;

        Ok(geo_location)
    }

    /// Publish `new_reader` to all subsequent lookups. Readers already in
    /// flight keep serving from the previous snapshot and the old database is
    /// freed once the last of them drops it.
    pub fn refresh(&self, new_reader: maxminddb::Reader<MmdbSource>) {
        let previous_epoch = self.build_epoch();
        let new_epoch = new_reader.metadata().build_epoch;
        let previous = self.reader.swap(Some(Arc::new(new_reader)));
        self.note_arrival_if(previous.is_none());
        info!(
            previous_build_epoch = previous_epoch,
            new_build_epoch = new_epoch,
            "swapped in refreshed GeoLite2 city database"
        );
    }

    /// Counted after the reader is published, so anyone who sees the new count
    /// also sees the database.
    fn note_arrival_if(&self, arrived: bool) {
        if arrived {
            self.databases_arrived
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }

    /// See [`GeoIpService::databases_arrived`].
    pub fn databases_arrived(&self) -> u64 {
        self.databases_arrived
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Publish `new_reader` as the ASN database for all subsequent lookups.
    pub fn refresh_asn(&self, new_reader: maxminddb::Reader<MmdbSource>) {
        let previous_epoch = self.asn_build_epoch();
        let new_epoch = new_reader.metadata().build_epoch;
        let previous = self.asn_reader.swap(Some(Arc::new(new_reader)));
        self.note_arrival_if(previous.is_none());
        info!(
            previous_build_epoch = previous_epoch,
            new_build_epoch = new_epoch,
            "swapped in GeoLite2 ASN database"
        );
    }

    /// `build_epoch` from the loaded database's metadata: the Unix timestamp
    /// MaxMind stamped the build with, which is the real age of the data (a
    /// freshly downloaded file can still hold a months-old build). `None` while
    /// no city database is loaded.
    pub fn build_epoch(&self) -> Option<u64> {
        self.reader
            .load()
            .as_ref()
            .map(|reader| reader.metadata().build_epoch)
    }

    /// Whether an ASN database is loaded, i.e. whether hosting-provider
    /// classification is active at all.
    pub fn has_asn_database(&self) -> bool {
        self.asn_reader.load().is_some()
    }

    /// `build_epoch` of the loaded ASN database, `None` when none is loaded.
    pub fn asn_build_epoch(&self) -> Option<u64> {
        self.asn_reader
            .load()
            .as_ref()
            .map(|reader| reader.metadata().build_epoch)
    }

    /// Look up the ASN for `ip` and classify it as a hosting provider. Any
    /// lookup/decode failure degrades to "unknown" (all `None`) rather than
    /// failing the whole geolocation — the City lookup already succeeded and
    /// callers shouldn't lose city/country data over an optional signal.
    fn lookup_asn(&self, ip: IpAddr) -> AsnLookup {
        let asn_reader = self.asn_reader.load();
        let Some(asn_reader) = asn_reader.as_ref() else {
            return AsnLookup::default();
        };

        let asn_data = match asn_reader
            .lookup(ip)
            .and_then(|result| result.decode::<geoip2::Asn>())
        {
            Ok(Some(data)) => data,
            // Not announced by any AS the database knows: a definite "not a
            // known hosting network", not an unknown.
            Ok(None) => {
                return AsnLookup {
                    is_hosting_provider: Some(false),
                    ..AsnLookup::default()
                }
            }
            Err(e) => {
                debug!("ASN lookup failed for IP {}: {}", ip, e);
                return AsnLookup::default();
            }
        };

        let org = asn_data.autonomous_system_organization.map(str::to_string);
        let number = asn_data.autonomous_system_number;
        let is_hosting = classify_hosting(number, org.as_deref());

        AsnLookup {
            org,
            number,
            is_hosting_provider: Some(is_hosting),
        }
    }

    fn extract_geo_location(city_data: &geoip2::City<'_>) -> GeoLocation {
        // Extract country information
        let country = city_data.country.names.english.map(String::from);
        let country_code = city_data.country.iso_code.map(String::from);
        let continent_code = city_data.continent.code.map(String::from);
        let is_eu = city_data.country.is_in_european_union.unwrap_or(false);

        // Extract city name
        let city_name = city_data.city.names.english.map(String::from);

        // Extract region from first subdivision
        let region = city_data
            .subdivisions
            .first()
            .and_then(|sub| sub.names.english)
            .map(String::from);

        // Extract location data
        let latitude = city_data.location.latitude;
        let longitude = city_data.location.longitude;
        let timezone = city_data.location.time_zone.map(String::from);

        GeoLocation {
            country,
            country_code,
            continent_code,
            city: city_name,
            latitude,
            longitude,
            region,
            timezone,
            is_eu,
            asn_org: None,
            asn_number: None,
            is_hosting_provider: None,
        }
    }
}

/// Mock GeoIP service for local development
pub struct MockGeoIpService;

impl Default for MockGeoIpService {
    fn default() -> Self {
        Self::new()
    }
}

impl MockGeoIpService {
    pub fn new() -> Self {
        Self
    }

    pub async fn geolocate(&self, ip: IpAddr) -> Result<GeoLocation, GeoIpError> {
        // For localhost/private IPs, return random city data
        if ip.is_loopback() || Self::is_private_ip(&ip) {
            info!("Mock geolocating IP: {} (localhost/private)", ip);
            return Self::random_mock_location();
        }

        // For other IPs, return a generic response
        info!("Mock geolocating IP: {} (external)", ip);
        Ok(GeoLocation {
            country: Some("Unknown".to_string()),
            country_code: Some("XX".to_string()),
            continent_code: None,
            city: Some("Unknown".to_string()),
            latitude: Some(0.0),
            longitude: Some(0.0),
            region: Some("Unknown".to_string()),
            timezone: Some("UTC".to_string()),
            is_eu: false,
            asn_org: None,
            asn_number: None,
            is_hosting_provider: None,
        })
    }

    fn random_mock_location() -> Result<GeoLocation, GeoIpError> {
        let mut rng = rand::rng();
        let mock_city = MOCK_CITIES
            .choose(&mut rng)
            .ok_or_else(|| GeoIpError::Other("Failed to select mock city".to_string()))?;

        Ok(GeoLocation {
            country: Some(mock_city.country.to_string()),
            country_code: Some(mock_city.country_code.to_string()),
            continent_code: None,
            city: Some(mock_city.city.to_string()),
            latitude: Some(mock_city.latitude),
            longitude: Some(mock_city.longitude),
            region: Some(mock_city.region.to_string()),
            timezone: Some(mock_city.timezone.to_string()),
            is_eu: mock_city.is_eu,
            asn_org: None,
            asn_number: None,
            is_hosting_provider: None,
        })
    }

    fn is_private_ip(ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(ipv4) => ipv4.is_private() || ipv4.is_link_local(),
            IpAddr::V6(ipv6) => ipv6.is_loopback() || ipv6.is_unique_local(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geo_mock_flag_accepts_only_true() {
        assert!(parse_geo_mock_flag(Some("true")));
        assert!(parse_geo_mock_flag(Some(" TRUE ")));
        assert!(!parse_geo_mock_flag(Some("1")));
        assert!(!parse_geo_mock_flag(Some("false")));
        assert!(!parse_geo_mock_flag(None));
    }

    #[test]
    fn test_non_global_addresses_are_not_geolocatable() {
        for ip in [
            "10.0.0.5",
            "172.17.0.1", // default Docker bridge
            "192.168.1.20",
            "127.0.0.1",
            "169.254.10.1",
            "100.64.0.1", // CGNAT
            "192.0.2.1",  // documentation
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "2001:db8::1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!is_geolocatable(ip), "{ip} must not be looked up");
        }
    }

    #[test]
    fn test_public_and_ipv4_aliased_addresses_are_geolocatable() {
        for ip in [
            "8.8.8.8",
            "81.2.69.142",
            "2a02:c7f:1234::1",
            "::ffff:8.8.8.8",
            "2002:0808:0808::1", // 6to4, aliased to 8.8.8.8 by MaxMind
            "2001:0:4136:e378:8000:63bf:3fff:fdd2", // Teredo
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_geolocatable(ip), "{ip} must be looked up");
        }
    }

    /// `temps serve` used to exit about 30 seconds in on a host with no city
    /// database and no way to download one. It starts instead, and lookups say
    /// why they have no answer.
    #[tokio::test]
    async fn a_missing_city_database_degrades_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let service = MaxMindGeoIpService::load(
            &dir.path().join("GeoLite2-City.mmdb"),
            &dir.path().join("GeoLite2-ASN.mmdb"),
        )
        .expect("a missing file must not fail startup");
        let service = GeoIpService::MaxMind(Arc::new(service));

        assert_eq!(service.build_epoch(), None);
        assert!(!service.has_asn_database());

        let ip: IpAddr = "8.8.8.8".parse().unwrap();
        let error = service.geolocate(ip).await.unwrap_err();
        assert!(matches!(error, GeoIpError::DatabaseNotLoaded { .. }));
        // Not a miss: an expected miss is a verdict about the address, and
        // `IpAddressService` stores it as "not a hosting network". No database
        // says nothing about the address, so it goes through the failure path,
        // which keeps the stored row and logs through a latch, not per visitor.
        assert!(!error.is_expected_miss());
        assert!(error.to_string().contains("8.8.8.8"));

        // A private address is still answered without a lookup.
        let private: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(matches!(
            service.geolocate(private).await,
            Err(GeoIpError::NonGlobalAddress(_))
        ));
    }

    /// A file that is there but unreadable is something wrong, not something
    /// not set up yet, and is still reported at startup.
    #[test]
    fn a_corrupt_city_database_still_fails_startup() {
        let dir = tempfile::tempdir().unwrap();
        let city = dir.path().join("GeoLite2-City.mmdb");
        std::fs::write(&city, b"not a database").unwrap();

        let error = MaxMindGeoIpService::load(&city, &dir.path().join("GeoLite2-ASN.mmdb"))
            .err()
            .expect("a corrupt file must fail");

        assert!(error.to_string().contains("GeoLite2-City.mmdb"), "{error}");
    }

    /// The database a degraded server was missing starts answering lookups as
    /// soon as it arrives, without a restart.
    #[tokio::test]
    async fn a_city_database_that_arrives_later_starts_serving_lookups() {
        let bundled =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../temps-cli/GeoLite2-City.mmdb");
        if !bundled.exists() {
            eprintln!("Skipping: {} not present", bundled.display());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let service = GeoIpService::MaxMind(Arc::new(
            MaxMindGeoIpService::load(
                &dir.path().join("GeoLite2-City.mmdb"),
                &dir.path().join("GeoLite2-ASN.mmdb"),
            )
            .unwrap(),
        ));

        let epoch = service
            .refresh_from_path_if_changed(&bundled)
            .unwrap()
            .expect("the first database is a change");

        assert_eq!(service.build_epoch(), Some(epoch));
        let ip: IpAddr = "8.8.8.8".parse().unwrap();
        assert!(!matches!(
            service.geolocate(ip).await,
            Err(GeoIpError::DatabaseNotLoaded { .. })
        ));
    }

    #[test]
    fn test_expected_misses_are_distinguished_from_failures() {
        let private: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(GeoIpError::NonGlobalAddress(private).is_expected_miss());
        assert!(GeoIpError::NotFound("No data found for IP: 1.2.3.4".into()).is_expected_miss());
        assert!(!GeoIpError::Other("Failed to decode city data".into()).is_expected_miss());
    }

    /// Regression: a private address reached the MaxMind lookup, came back
    /// "not found" and was logged at ERROR for every newly seen client on a
    /// container bridge network.
    #[tokio::test]
    async fn test_maxmind_answers_private_addresses_without_a_lookup() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../temps-cli/GeoLite2-City.mmdb");
        if !path.exists() {
            eprintln!("Skipping: {} not present", path.display());
            return;
        }
        let service = MaxMindGeoIpService {
            reader: ArcSwapOption::from_pointee(
                open_mmdb(&path).expect("open GeoLite2 city database"),
            ),
            asn_reader: ArcSwapOption::empty(),
            databases_arrived: std::sync::atomic::AtomicU64::new(0),
            expected_until: std::time::Instant::now(),
        };

        let private: IpAddr = "172.17.0.2".parse().unwrap();
        match service.geolocate(private).await {
            Err(GeoIpError::NonGlobalAddress(ip)) => assert_eq!(ip, private),
            other => panic!("expected NonGlobalAddress, got {other:?}"),
        }

        let public: IpAddr = "81.2.69.142".parse().unwrap();
        let location = service
            .geolocate(public)
            .await
            .expect("a public address in the database must still resolve");
        assert!(location.country_code.is_some());
    }

    /// A second load of the same database path must reuse the first reader
    /// rather than allocate another copy. This is the whole point of the memo:
    /// `temps serve` registers `GeoPlugin` once for the proxy and once for the
    /// console API, and GeoLite2-City.mmdb is ~58 MiB per copy.
    #[test]
    fn test_get_or_load_reuses_live_entry_for_same_path() {
        let cache: Mutex<HashMap<PathBuf, Weak<String>>> = Mutex::new(HashMap::new());
        let path = PathBuf::from("/data/GeoLite2-City.mmdb");

        let first = get_or_load(&cache, path.clone(), || Ok("loaded once".to_string()))
            .expect("first load should succeed");
        let second = get_or_load(&cache, path.clone(), || {
            panic!("second load must come from the memo, not re-read the database")
        })
        .expect("second load should hit the memo");

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(Arc::strong_count(&first), 2);
    }

    #[test]
    fn test_get_or_load_keys_on_path() {
        let cache: Mutex<HashMap<PathBuf, Weak<String>>> = Mutex::new(HashMap::new());

        let a = get_or_load(
            &cache,
            PathBuf::from("/a/City.mmdb"),
            || Ok("a".to_string()),
        )
        .expect("load a");
        let b = get_or_load(
            &cache,
            PathBuf::from("/b/City.mmdb"),
            || Ok("b".to_string()),
        )
        .expect("load b");

        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(*a, "a");
        assert_eq!(*b, "b");
    }

    /// The memo holds `Weak`, so once every consumer drops its handle the
    /// database is freed and a later caller reloads it instead of resurrecting
    /// a dangling entry.
    #[test]
    fn test_get_or_load_reloads_after_all_handles_dropped() {
        let cache: Mutex<HashMap<PathBuf, Weak<String>>> = Mutex::new(HashMap::new());
        let path = PathBuf::from("/data/GeoLite2-City.mmdb");

        let first = get_or_load(&cache, path.clone(), || Ok("first".to_string()))
            .expect("first load should succeed");
        drop(first);

        let reloaded = get_or_load(&cache, path.clone(), || Ok("second".to_string()))
            .expect("reload after drop should succeed");
        assert_eq!(*reloaded, "second");
    }

    /// A failed load must not poison the memo: the next caller retries.
    #[test]
    fn test_get_or_load_does_not_cache_failures() {
        let cache: Mutex<HashMap<PathBuf, Weak<String>>> = Mutex::new(HashMap::new());
        let path = PathBuf::from("/data/GeoLite2-City.mmdb");

        let failed = get_or_load(&cache, path.clone(), || {
            Err(GeoIpError::Other("database missing".to_string()))
        });
        assert!(failed.is_err());

        let recovered = get_or_load(&cache, path.clone(), || Ok("now present".to_string()))
            .expect("retry after a failed load should succeed");
        assert_eq!(*recovered, "now present");
    }

    /// The case the mapping has to survive: an operator refreshing the database
    /// with `cp`, which truncates and rewrites the *existing* inode. Mapping the
    /// operator's file directly would give torn reads or SIGBUS here.
    #[test]
    fn private_mapping_survives_the_source_being_rewritten_in_place() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("GeoLite2-City.mmdb");
        let original = vec![b'A'; 256 * 1024];
        std::fs::write(&path, &original).expect("seed database");

        let mapping = private_mapping(&path).expect("stage a private copy");
        assert_eq!(mapping.len(), original.len());

        // Exactly what `cp src dest` does to an existing dest: same inode,
        // truncated and rewritten shorter.
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .expect("reopen for truncation");
        handle.write_all(b"replaced").expect("rewrite in place");
        handle.sync_all().expect("flush");
        drop(handle);

        // The mapping is of a private inode, so it is unchanged and safe to read.
        assert_eq!(mapping.len(), original.len());
        assert!(mapping.iter().all(|byte| *byte == b'A'));
    }

    #[test]
    fn private_mapping_reports_a_missing_source_instead_of_panicking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("absent.mmdb");
        assert!(private_mapping(&missing).is_err());
    }

    #[test]
    fn test_open_mmdb_missing_file_is_a_recoverable_error() {
        // The ASN database is optional and its absence must stay a plain
        // `Err` the caller can degrade on, not a panic. `open_mmap` is
        // `unsafe`, so this also pins that a missing path is rejected before
        // any mapping is attempted.
        let missing = std::path::Path::new("/nonexistent/definitely-not-here.mmdb");
        assert!(open_mmdb(missing).is_err());
    }

    #[test]
    fn classify_hosting_catches_clouds_whose_org_name_has_no_keyword() {
        // Org names the substring heuristic alone misses.
        assert!(!is_hosting_org("Tencent Building, Kejizhongyi Avenue"));
        assert!(classify_hosting(
            Some(132203),
            Some("Tencent Building, Kejizhongyi Avenue")
        ));
        assert!(classify_hosting(
            Some(45102),
            Some("Alibaba (US) Technology Co., Ltd.")
        ));
        assert!(classify_hosting(Some(396982), Some("Google LLC")));
    }

    #[test]
    fn classify_hosting_never_flags_privacy_relays() {
        // "Cloudflare" contains "cloud", so the name heuristic alone would
        // drop iCloud Private Relay and WARP users.
        assert!(is_hosting_org("Cloudflare, Inc."));
        assert!(!classify_hosting(Some(13335), Some("Cloudflare, Inc.")));
        // A regional Cloudflare ASN that is not in the number list is still
        // caught by the organization-name allowlist.
        assert!(!classify_hosting(
            Some(139242),
            Some("Cloudflare Sydney, LLC")
        ));
        assert!(!classify_hosting(
            Some(36183),
            Some("Akamai Technologies, Inc.")
        ));
        assert!(!classify_hosting(Some(54113), Some("Fastly, Inc.")));
    }

    #[test]
    fn classify_hosting_never_flags_consumer_vpn_egress_networks() {
        // Default-on exclusion must not silently drop people on a commercial
        // VPN, whose exits mostly sit in these networks.
        assert!(!classify_hosting(Some(62240), Some("Clouvider Limited")));
        assert!(!classify_hosting(Some(9009), Some("M247 Europe SRL")));
        assert!(!classify_hosting(Some(60068), Some("Datacamp Limited")));
        assert!(!classify_hosting(Some(21859), Some("Zenlayer Inc")));
    }

    #[test]
    fn classify_hosting_falls_back_to_the_org_name() {
        assert!(classify_hosting(Some(64500), Some("Example Hosting Ltd")));
        assert!(classify_hosting(None, Some("Hetzner Online GmbH")));
        assert!(!classify_hosting(
            Some(7922),
            Some("Comcast Cable Communications, LLC")
        ));
        assert!(!classify_hosting(None, None));
        assert!(!classify_hosting(Some(64500), None));
    }

    /// Regression check against the ASN database shipped in the repository:
    /// the public cloud ranges behind typical datacenter bot traffic are
    /// classified as hosting, and privacy relays are not. Skips when the
    /// bundled databases are not present (e.g. a source tarball without them).
    #[tokio::test]
    async fn bundled_asn_database_classifies_known_cloud_ranges() {
        let cli_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../temps-cli");
        let city_path = cli_dir.join("GeoLite2-City.mmdb");
        let asn_path = cli_dir.join("GeoLite2-ASN.mmdb");
        if !city_path.exists() || !asn_path.exists() {
            println!("Bundled GeoLite2 databases not present, skipping");
            return;
        }
        let service = MaxMindGeoIpService {
            reader: ArcSwapOption::from_pointee(
                open_mmdb(&city_path).expect("open bundled city db"),
            ),
            asn_reader: ArcSwapOption::from_pointee(
                open_mmdb(&asn_path).expect("open bundled ASN db"),
            ),
            databases_arrived: std::sync::atomic::AtomicU64::new(0),
            expected_until: std::time::Instant::now(),
        };
        assert!(service.has_asn_database());

        let cases: &[(&str, bool)] = &[
            ("43.134.0.1", true),  // Tencent Cloud
            ("47.74.0.1", true),   // Alibaba Cloud
            ("34.87.0.1", true),   // Google Cloud
            ("52.95.110.1", true), // AWS
            ("165.22.0.1", true),  // DigitalOcean
            ("1.1.1.1", false),    // Cloudflare (relay allowlist)
            ("104.16.0.1", false), // Cloudflare (relay allowlist)
        ];
        for (ip, expected) in cases {
            let ip: IpAddr = ip.parse().expect("valid test IP");
            let location = service.geolocate(ip).await.expect("bundled db covers IP");
            assert!(location.asn_number.is_some(), "{} should have an ASN", ip);
            assert_eq!(
                location.is_hosting_provider,
                Some(*expected),
                "{} (AS{:?} {:?})",
                ip,
                location.asn_number,
                location.asn_org
            );
        }
    }

    #[test]
    fn test_known_hosting_orgs_detected() {
        assert!(is_hosting_org("EGIHosting"));
        assert!(is_hosting_org("Subnet Digital LLC (SDL-166)"));
        assert!(is_hosting_org("Hetzner Online GmbH"));
        assert!(is_hosting_org("Amazon.com, Inc."));
        assert!(is_hosting_org("DigitalOcean, LLC"));
        assert!(is_hosting_org("OVH SAS"));
    }

    #[test]
    fn test_residential_isp_not_flagged() {
        assert!(!is_hosting_org("Comcast Cable Communications, LLC"));
        assert!(!is_hosting_org("Verizon Communications"));
        assert!(!is_hosting_org("British Telecommunications PLC"));
    }

    #[test]
    fn test_empty_org_not_flagged() {
        assert!(!is_hosting_org(""));
        assert!(!is_hosting_org("   "));
    }

    #[test]
    fn test_case_insensitive_match() {
        assert!(is_hosting_org("SUBNET DIGITAL LLC"));
        assert!(is_hosting_org("subnet digital llc"));
    }

    #[test]
    fn mmdb_resolution_watches_data_dir_when_download_is_pending() {
        let unique = format!(
            "temps-geo-resolution-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        );
        let cwd = std::env::temp_dir().join(&unique).join("cwd");
        let data_dir = std::env::temp_dir().join(&unique).join("data");

        assert_eq!(
            resolve_mmdb_path_from("GeoLite2-City.mmdb", &cwd, Some(&data_dir)),
            data_dir.join("GeoLite2-City.mmdb")
        );
    }

    #[test]
    fn mmdb_resolution_keeps_existing_cwd_file_precedence() {
        let root = std::env::temp_dir().join(format!("temps-geo-existing-{}", std::process::id()));
        let cwd = root.join("cwd");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&cwd).expect("create test cwd");
        let cwd_file = cwd.join("GeoLite2-City.mmdb");
        std::fs::write(&cwd_file, b"test").expect("write test mmdb placeholder");

        assert_eq!(
            resolve_mmdb_path_from("GeoLite2-City.mmdb", &cwd, Some(&data_dir)),
            cwd_file
        );

        std::fs::remove_dir_all(&root).expect("remove test directories");
    }
}
