// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Preview gateway authentication for Pingora.
//!
//! When a request hits a hostname matching
//! `ws-<sandbox_hex>-<port>.<preview_domain>`, the proxy looks up the
//! sandbox's [`PreviewGate`], checks the request against it (see
//! [`check_preview_auth`]), and on success forwards the request to the local
//! preview gateway at `127.0.0.1:8090` (or the worker preview relay).
//!
//! Every sandbox's preview access is one of `temps_login` (the default: a
//! signed-in Temps user who may open the sandbox), `password` or `public`,
//! always behind its optional IP allow-list.
//!
//! On top of that mode, a sandbox's owner may name ports and paths that
//! need no credential at all (`sandboxes.public_access`, see
//! [`temps_workload::SandboxPublicAccess`]): a whole port, or exact paths
//! and `/*` prefixes on one. That is the only way a caller which holds no
//! cookie and cannot sign in — a provider calling back, a script, another
//! service — reaches a gated sandbox. The IP allow-list still applies, and
//! every path no rule names is gated exactly as before.
//!
//! In `password` access, unauthenticated requests are redirected to a
//! form-based login page at `/__temps/preview/login` (handled in
//! [`crate::handler::preview_wall`] and `proxy.rs`). In `temps_login`
//! access, a page load is redirected to the console's `/ingress/login`,
//! which sends the visitor back with an exchange grant the proxy trades for
//! a host-only session cookie. HTTP Basic auth is **not** supported — browsers cache Basic
//! credentials unpredictably across subdomains and some clients refuse to
//! send them over plain HTTP. Cookie + form is the only supported flow.
//!
//! Design notes:
//! - The preview gateway itself is a dumb TCP-level reverse proxy bound to
//!   loopback. All authentication happens here in Pingora so the gateway never
//!   needs to talk to the database.
//! - Failures are rate-limited per (client_ip, sandbox_hex) using an in-memory
//!   sliding window. This is best-effort and resets on proxy restart.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use moka::future::Cache;
use parking_lot::Mutex;
use sea_orm::EntityTrait;
use temps_core::CookieCrypto;
use temps_database::DbConnection;
use tracing::{debug, warn};

/// Cookie name template for sandbox previews (`temps_preview_sbx_<hex>`).
pub const PREVIEW_SANDBOX_COOKIE_PREFIX: &str = "temps_preview_sbx_";

/// How long a preview session cookie is valid before the user is asked to
/// re-enter the password. Rotating the password invalidates cookies
/// immediately regardless of this TTL.
pub const PREVIEW_COOKIE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How close to expiry a valid preview cookie must be before it is renewed.
/// Owner unlock bridges remain idempotent outside this window.
pub const PREVIEW_COOKIE_REFRESH_WINDOW: Duration = Duration::from_secs(60 * 60);

/// Preview session grants are defined in `temps-core` so the sandbox API can
/// mint what this module verifies without either crate depending on the other.
/// Re-exported here because callers have always reached for them via
/// `preview_auth`.
pub use temps_core::{
    encode_preview_session_grant, sanitize_preview_next, validate_preview_session_grant_envelope,
    verify_preview_session_grant, PreviewGrantError, PREVIEW_SESSION_GRANT_MAX_TTL,
    PREVIEW_SESSION_GRANT_TTL, PREVIEW_SESSION_GRANT_VERSION,
};

/// Maximum number of failed auth attempts allowed per (client_ip, sandbox_hex)
/// inside [`RATE_LIMIT_WINDOW`] before the proxy starts rejecting with 429.
pub(crate) const MAX_FAILURES: u32 = 10;

/// Sliding window for rate limiting failed auth attempts.
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// The hash a password that did not match `stored` still has to be checked
/// against: the sandbox's current one, when it is a different hash. Checking
/// the same hash again would only cost a second slot for the same answer.
pub(crate) fn hash_to_recheck<'a>(stored: &str, fresh: Option<&'a str>) -> Option<&'a str> {
    fresh.filter(|fresh| *fresh != stored)
}

/// Parsed preview hostname components.
///
/// `hex` is the 16-hex suffix of the sandbox `sbx_<hex>` public_id, stored
/// lowercase to avoid case-sensitivity bugs in cookie names and log output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewHost {
    pub hex: String,
    pub port: u16,
}

impl PreviewHost {
    /// Human-readable label for logs.
    pub fn label(&self) -> &str {
        &self.hex
    }
}

/// Derives a Pingora connection-pool partition key (`HttpPeer::group_key`)
/// from a preview target and request. All preview traffic is forwarded through the same
/// physical peer (`PREVIEW_GATEWAY_PEER`), so without a distinguishing
/// `group_key`, every sandbox's requests look like the same logical peer to
/// Pingora's connection pool: pooling is keyed by `Peer::reuse_hash()`
/// (`HttpPeer`'s hash includes `group_key`, address, scheme, and SNI — see
/// pingora-core's `upstreams/peer.rs`), and a pooled keep-alive connection
/// opened while serving one sandbox can be handed back out to serve a
/// different sandbox's request on a completely different hostname —
/// silently splicing one app's bytes into another's response. The gateway
/// consumes and strips its bearer token at the start of each TCP connection,
/// so that connection must also never carry a second HTTP request. Folding
/// the request id into `group_key` gives every request its own pool partition;
/// retries of that same request remain stable without permitting later
/// requests to reuse the authenticated connection.
pub fn preview_request_group_key(host: &PreviewHost, request_id: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    host.hex.hash(&mut hasher);
    host.port.hash(&mut hasher);
    request_id.hash(&mut hasher);
    hasher.finish()
}

/// Parse a hostname against `ws-<hex>-<port>.<preview_domain>`.
///
/// `preview_domain` may start with `*.` (wildcard form) — the leading `*.` is
/// stripped before comparison. The label must be exactly 16 hex chars (the
/// suffix of a sandbox `sbx_<hex>` public_id). The port must be a non-zero
/// `u16`.
pub fn parse_preview_host(host: &str, preview_domain: &str) -> Option<PreviewHost> {
    let domain = preview_domain.trim_start_matches("*.");
    let host_no_port = host.split(':').next()?.to_ascii_lowercase();
    let suffix = format!(".{}", domain.to_ascii_lowercase());
    let label = host_no_port.strip_suffix(&suffix)?;

    // label must be `ws-<hex>-<port>`
    let rest = label.strip_prefix("ws-")?;
    let (sid_str, port_str) = rest.rsplit_once('-')?;

    let port: u16 = port_str.parse().ok()?;
    if port == 0 {
        return None;
    }

    if sid_str.len() != 16 || !sid_str.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }

    Some(PreviewHost {
        hex: sid_str.to_ascii_lowercase(),
        port,
    })
}

/// Outcome of preview auth processing.
#[derive(Debug)]
pub enum PreviewAuthOutcome {
    /// Auth succeeded — forward the request to the preview gateway, or to
    /// the worker preview relay when `on_worker`.
    Allow { host: PreviewHost, on_worker: bool },
    /// `password` access and no valid cookie — reply with 303 redirect to
    /// the login form.
    LoginRequired { host: PreviewHost },
    /// Too many failed attempts — reply with 429.
    RateLimited { host: PreviewHost },
    /// Target sandbox does not exist (or DB lookup failed).
    NotFound { host: PreviewHost },
    /// The sandbox has an IP allow-list and the client address is not on
    /// it, or is unknown: reply 403 naming the address and how to change
    /// the list. Checked before every access mode.
    IpDenied {
        host: PreviewHost,
        client_ip: Option<IpAddr>,
    },
    /// `password` access with no password hash stored: never served. The
    /// database refuses this state; the proxy fails closed if it sees it.
    PasswordMissing { host: PreviewHost },
    /// `temps_login` access and no valid session grant: send a browser to
    /// the console login, answer anything else 401.
    TempsLoginRequired { host: PreviewHost, sandbox_id: i32 },
    /// A public rule admits this request, but the sandbox is not running,
    /// so nothing can serve it: answer 503 with `Retry-After` rather than
    /// let the gateway report a connection failure. The caller holds no
    /// cookie and may be a machine whose only recovery is to retry, and it
    /// must never read a success the sandbox never saw.
    NotRunning {
        host: PreviewHost,
        /// The row's status, for the log line and the response body.
        status: String,
    },
}

/// SHA-256 of the full argon2 PHC hash, truncated to 16 hex chars. Folded
/// into the cookie payload so rotating the password (which changes the
/// argon2 hash) immediately invalidates every live cookie for that sandbox.
pub fn hash_fingerprint(hash: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(hash.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..8]) // 16 hex chars
}

/// Encode a fresh preview cookie value: `subject|fingerprint|expires_unix`,
/// then encrypted+authenticated by `CookieCrypto` (AES-256-GCM). The subject
/// is the sandbox `sbx_<hex>` public_id and must not contain `|`.
pub fn encode_preview_cookie_subject(
    crypto: &CookieCrypto,
    subject: &str,
    password_hash: &str,
    now: SystemTime,
) -> Option<String> {
    if subject.contains('|') {
        return None;
    }
    let exp = now
        .checked_add(PREVIEW_COOKIE_TTL)?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    let payload = format!("{}|{}|{}", subject, hash_fingerprint(password_hash), exp);
    crypto.encrypt(&payload).ok()
}

/// Validate a previously issued preview cookie. Returns true iff the cookie
/// decrypts cleanly, names the expected `subject`, was minted against the
/// current password hash (so rotation revokes), and has not expired.
pub fn verify_preview_cookie_subject(
    crypto: &CookieCrypto,
    cookie_value: &str,
    subject: &str,
    password_hash: &str,
    now: SystemTime,
) -> bool {
    preview_cookie_remaining_ttl(crypto, cookie_value, subject, password_hash, now).is_some()
}

/// Return the remaining lifetime of a valid cookie for this sandbox and
/// current password hash. Invalid, revoked, and expired cookies return `None`.
pub fn preview_cookie_remaining_ttl(
    crypto: &CookieCrypto,
    cookie_value: &str,
    subject: &str,
    password_hash: &str,
    now: SystemTime,
) -> Option<Duration> {
    let Ok(plain) = crypto.decrypt(cookie_value) else {
        return None;
    };
    let parts: Vec<&str> = plain.splitn(3, '|').collect();
    if parts.len() != 3 {
        return None;
    }
    if parts[0] != subject {
        return None;
    }
    if parts[1] != hash_fingerprint(password_hash) {
        return None;
    }
    let Ok(exp) = parts[2].parse::<u64>() else {
        return None;
    };
    let Ok(now_secs) = now.duration_since(UNIX_EPOCH) else {
        return None;
    };
    exp.checked_sub(now_secs.as_secs()).map(Duration::from_secs)
}

/// Combine every HTTP Cookie header field into the equivalent cookie-pair
/// sequence. HTTP/2 permits clients to split Cookie across multiple fields.
pub fn combine_cookie_header_values<'a>(
    headers: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let values = headers.into_iter().collect::<Vec<_>>();
    if values.is_empty() {
        None
    } else {
        Some(values.join("; "))
    }
}

/// Pull a single cookie value out of a `Cookie:` header by name.
pub fn extract_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    extract_cookie_values(cookie_header, name)
        .into_iter()
        .next()
}

/// Return every cookie value with `name`, preserving header order.
///
/// Browsers can legitimately send duplicate names when an older parent-domain
/// preview cookie coexists with the newer host-only partitioned cookie. Cookie
/// ordering is not a security boundary, so authentication must accept any
/// value that validates instead of blindly trusting the first one.
pub fn extract_cookie_values<'a>(cookie_header: &'a str, name: &str) -> Vec<&'a str> {
    let mut values = Vec::new();
    for pair in cookie_header.split(';') {
        let pair = pair.trim();
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                values.push(v);
            }
        }
    }
    values
}

/// Return true when no cookie candidate is valid with more than the refresh
/// window remaining. Duplicate names are all considered.
pub fn preview_cookie_needs_refresh(
    crypto: &CookieCrypto,
    cookie_header: Option<&str>,
    cookie_name: &str,
    subject: &str,
    password_hash: &str,
    now: SystemTime,
) -> bool {
    !cookie_header.is_some_and(|header| {
        extract_cookie_values(header, cookie_name)
            .iter()
            .any(|value| {
                preview_cookie_remaining_ttl(crypto, value, subject, password_hash, now)
                    .is_some_and(|remaining| remaining > PREVIEW_COOKIE_REFRESH_WINDOW)
            })
    })
}

/// Build the `Set-Cookie` header for a sandbox preview cookie.
pub fn build_set_cookie_sandbox(
    public_id_suffix: &str,
    cookie_value: &str,
    preview_domain: &str,
    secure: bool,
) -> String {
    // `Secure` is only emitted when the request came in over TLS. Browsers
    // silently drop `Secure` cookies sent over plain HTTP, which would
    // completely break preview auth for self-hosted setups running without
    // TLS (e.g. `http://host.docker.internal:8080`).
    // An authenticated unlock bridge may run inside a cross-site iframe.
    // HTTPS previews therefore need an explicitly partitioned cookie;
    // `SameSite=Lax` is omitted from iframe redirects by modern browsers.
    // Plain HTTP cannot use SameSite=None or Partitioned because both require
    // Secure, so retain the local/self-hosted Lax behavior there.
    let scope_and_security = if secure {
        // Host-only is the most interoperable CHIPS scope and is sufficient:
        // the login POST and every request it unlocks use this exact host.
        "; Secure; SameSite=None; Partitioned"
    } else {
        // HTTP cannot use CHIPS; retain the parent-domain scope used by local
        // multi-port preview hosts.
        let domain = preview_domain.trim_start_matches("*.");
        return format!(
            "{PREVIEW_SANDBOX_COOKIE_PREFIX}{public_id_suffix}={cookie_value}; Domain=.{domain}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
            PREVIEW_COOKIE_TTL.as_secs()
        );
    };
    let ttl = PREVIEW_COOKIE_TTL.as_secs();
    format!(
        "{PREVIEW_SANDBOX_COOKIE_PREFIX}{public_id_suffix}={cookie_value}; Path=/; HttpOnly{scope_and_security}; Max-Age={ttl}"
    )
}

#[derive(Debug, Default)]
struct FailureState {
    count: u32,
    window_start: Option<Instant>,
}

/// Hard cap on distinct (ip, sandbox_hex) pairs tracked concurrently.
/// An attacker spraying unique IPs/hex labels can no longer grow this map
/// without bound — at the cap we sweep expired entries, and if that fails
/// to free space we drop an arbitrary entry in constant time.
const MAX_TRACKED_ENTRIES: usize = 65_536;

#[derive(Debug)]
struct LimiterAdmissionState {
    last_expiry_sweep: Instant,
}

/// What a limiter entry is about. Sandbox logins are keyed by the
/// sandbox's hex label; environment password walls by the environment id,
/// which needs no allocation per request and can never collide with a
/// label.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LimiterSubject {
    Sandbox(String),
    PasswordWall(i32),
}

/// In-memory rate limiter for preview auth failures.
#[derive(Debug)]
pub struct PreviewAuthLimiter {
    failures: DashMap<(IpAddr, LimiterSubject), FailureState>,
    admission: Mutex<LimiterAdmissionState>,
}

impl Default for PreviewAuthLimiter {
    fn default() -> Self {
        Self {
            failures: DashMap::new(),
            admission: Mutex::new(LimiterAdmissionState {
                last_expiry_sweep: Instant::now(),
            }),
        }
    }
}

impl PreviewAuthLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if the (ip, sandbox_hex) pair is currently rate-limited.
    pub fn is_blocked(&self, ip: IpAddr, hex: &str) -> bool {
        let entry = self
            .failures
            .get(&(ip, LimiterSubject::Sandbox(hex.to_string())));
        let Some(state) = entry else { return false };
        let Some(start) = state.window_start else {
            return false;
        };
        if start.elapsed() > RATE_LIMIT_WINDOW {
            return false;
        }
        state.count >= MAX_FAILURES
    }

    pub fn record_failure(&self, ip: IpAddr, hex: &str) {
        self.bump((ip, LimiterSubject::Sandbox(hex.to_string())));
    }

    /// Atomically take one sandbox login attempt for (ip, sandbox). Returns
    /// `false` when the window's attempts are used up. Like
    /// [`Self::try_admit_password_wall`], the attempt is counted before the
    /// password is checked: a check waits for a slot, and a burst of
    /// concurrent guesses would all pass a limit that only looked at the
    /// failures recorded so far. A correct password clears the entry with
    /// [`Self::record_success`].
    pub fn try_admit_sandbox_login(&self, ip: IpAddr, hex: &str) -> bool {
        self.bump((ip, LimiterSubject::Sandbox(hex.to_string()))) <= MAX_FAILURES
    }

    /// Atomically take one password-wall attempt for (ip, environment).
    /// Returns `false` when the window's attempts are used up. The attempt
    /// is counted before the caller verifies anything, so a burst of
    /// concurrent guesses cannot all slip past a check that only looked at
    /// failures recorded so far; a correct password then clears the entry
    /// with [`Self::clear_password_wall`].
    pub fn try_admit_password_wall(&self, ip: IpAddr, environment_id: i32) -> bool {
        self.bump((ip, LimiterSubject::PasswordWall(environment_id))) <= MAX_FAILURES
    }

    /// Forget the password-wall attempts for (ip, environment) after a
    /// successful login.
    pub fn clear_password_wall(&self, ip: IpAddr, environment_id: i32) {
        self.failures
            .remove(&(ip, LimiterSubject::PasswordWall(environment_id)));
    }

    /// Count one attempt against `key` and return the count in the current
    /// window. The read-modify-write happens under the entry's shard lock,
    /// so concurrent callers see distinct, increasing counts. The common
    /// path takes no other lock; only an insert that pushes the map past
    /// its cap pays for eviction.
    fn bump(&self, key: (IpAddr, LimiterSubject)) -> u32 {
        // The entry API inserts or increments under the shard lock, so two
        // first attempts for one key never both read as the first. The
        // guard is dropped before any eviction, which walks every shard.
        let (count, inserted) = {
            let mut entry = self.failures.entry(key.clone()).or_insert(FailureState {
                count: 0,
                window_start: None,
            });
            let inserted = entry.window_start.is_none();
            Self::increment_failure(&mut entry);
            (entry.count, inserted)
        };

        if inserted && self.failures.len() > MAX_TRACKED_ENTRIES {
            self.trim_to_cap(&key);
        }
        count
    }

    /// Bring the map back under [`MAX_TRACKED_ENTRIES`] after an insert
    /// pushed it over. Serialized so concurrent over-inserts each evict
    /// exactly what they added: sweep expired entries at most once per
    /// rate-limit window (scanning the whole map for every unique attacker
    /// would turn the limiter into a CPU-amplification vector), otherwise
    /// drop arbitrary entries other than `keep` in constant time each. The
    /// limiter is best-effort at the cap either way; memory and per-request
    /// work stay bounded.
    fn trim_to_cap(&self, keep: &(IpAddr, LimiterSubject)) {
        let mut admission = self.admission.lock();
        if self.failures.len() > MAX_TRACKED_ENTRIES
            && admission.last_expiry_sweep.elapsed() >= RATE_LIMIT_WINDOW
        {
            self.evict_expired();
            admission.last_expiry_sweep = Instant::now();
        }
        while self.failures.len() > MAX_TRACKED_ENTRIES {
            let victim = self
                .failures
                .iter()
                .find(|entry| entry.key() != keep)
                .map(|entry| entry.key().clone());
            match victim {
                Some(victim) => {
                    self.failures.remove(&victim);
                }
                None => break,
            }
        }
    }

    fn increment_failure(entry: &mut FailureState) {
        let now = Instant::now();
        match entry.window_start {
            Some(start) if start.elapsed() <= RATE_LIMIT_WINDOW => {
                entry.count = entry.count.saturating_add(1);
            }
            _ => {
                entry.window_start = Some(now);
                entry.count = 1;
            }
        }
    }

    pub fn record_success(&self, ip: IpAddr, hex: &str) {
        self.failures
            .remove(&(ip, LimiterSubject::Sandbox(hex.to_string())));
    }

    /// Drop all entries whose window has expired. O(n), but only called when
    /// we hit the cap — amortized cost is negligible under normal load.
    fn evict_expired(&self) {
        self.failures.retain(|_, state| match state.window_start {
            Some(start) => start.elapsed() <= RATE_LIMIT_WINDOW,
            None => false,
        });
    }
}

/// How a live sandbox's preview is gated, resolved from its row once, when
/// the lookup cache is filled: a request then does no parsing, locking or
/// I/O to decide. The same decision as the sandbox's compiled endpoint
/// ([`temps_routes::ingress::sandbox_endpoint`]): the IP allow-list first,
/// then the access mode — plus the public-access rules, which the compiled
/// endpoint has no policy for yet (`AccessPolicy` cannot express a
/// path-scoped exception), so they are enforced here only. A sandbox with
/// no rule — the default, and every sandbox before this existed — decides
/// identically either way.
#[derive(Debug)]
pub struct PreviewGate {
    /// `sandboxes.id`: the owner a Temps-login grant is signed for.
    pub sandbox_id: i32,
    /// Whether the sandbox runs on a worker node: its previews then go to
    /// the worker preview relay instead of the gateway.
    pub on_worker: bool,
    /// `preview_allowed_cidrs`, parsed. Consulted only when `restricted`.
    allowed: Vec<ipnetwork::IpNetwork>,
    /// Whether the stored allow-list has any entry, readable or not. An
    /// entry the proxy cannot parse narrows the list; it never opens it.
    restricted: bool,
    pub access: PreviewGateAccess,
    /// `public_access`, compiled. The named ports and paths that need no
    /// credential at all; everything else meets `access`. Empty for almost
    /// every sandbox, and then the matcher is one `is_empty` check.
    public: temps_workload::CompiledPublicAccess,
    /// The row's `status`. A public rule may admit a request the access
    /// mode would have refused, so this is the only route on which the
    /// proxy, rather than the gateway, answers for a sandbox that cannot
    /// serve: a sender holding no cookie needs a retryable answer naming
    /// the state, not the gateway's connection failure.
    status: Box<str>,
}

/// The access mode part of a [`PreviewGate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewGateAccess {
    /// Anyone holding the URL (and passing the allow-list).
    Public,
    /// A cookie minted against this argon2 hash by the password form.
    Password { password_hash: String },
    /// `password` access with no hash stored. The database refuses this
    /// state; if the proxy sees it anyway it serves nobody.
    PasswordMissing,
    /// A Temps session grant for this sandbox and host.
    TempsLogin,
}

impl PreviewGate {
    /// The gate for a live sandbox row.
    pub fn from_row(row: temps_entities::sandboxes::Model) -> Self {
        use temps_entities::ingress_mode::SandboxPreviewAccess;
        let mut allowed = Vec::with_capacity(row.preview_allowed_cidrs.len());
        for entry in &row.preview_allowed_cidrs {
            match entry.parse::<ipnetwork::IpNetwork>() {
                Ok(network) => allowed.push(network),
                Err(error) => warn!(
                    sandbox = %row.public_id,
                    entry = %entry,
                    error = %error,
                    "preview-auth: ignoring an unreadable preview allow-list entry; \
                     the allow-list still applies"
                ),
            }
        }
        let access = match (row.preview_access, row.preview_password_hash) {
            (SandboxPreviewAccess::Public, _) => PreviewGateAccess::Public,
            (SandboxPreviewAccess::Password, Some(password_hash)) => {
                PreviewGateAccess::Password { password_hash }
            }
            (SandboxPreviewAccess::Password, None) => PreviewGateAccess::PasswordMissing,
            (SandboxPreviewAccess::TempsLogin, _) => PreviewGateAccess::TempsLogin,
        };
        Self {
            sandbox_id: row.id,
            on_worker: row.node_id.is_some(),
            restricted: !row.preview_allowed_cidrs.is_empty(),
            allowed,
            access,
            public: row.public_access.0.compile(),
            status: row.status.into_boxed_str(),
        }
    }

    /// Whether `client_ip` passes the allow-list. An empty list admits
    /// every address; a non-empty one refuses an unknown address.
    /// IPv4-mapped IPv6 addresses are compared as IPv4.
    pub fn admits_ip(&self, client_ip: Option<IpAddr>) -> bool {
        if !self.restricted {
            return true;
        }
        let Some(ip) = client_ip else {
            return false;
        };
        let ip = ip.to_canonical();
        self.allowed.iter().any(|network| network.contains(ip))
    }

    /// Whether a request to `port` for `raw_path` needs no credential,
    /// because the sandbox's owner named that port or path public.
    ///
    /// Checked after the IP allow-list, never before it: a public rule says
    /// the caller needs no credential, not that it may come from anywhere.
    pub fn admits_public(&self, port: u16, raw_path: &str) -> bool {
        !self.public.is_empty() && self.public.admits(port, raw_path)
    }

    /// Whether the sandbox is running and can serve a request at all.
    pub fn is_serving(&self) -> bool {
        &*self.status == "running"
    }

    /// The row's lifecycle status, for a log line or a response body.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// The password hash a `password` gate checks cookies against.
    pub fn password_hash(&self) -> Option<&str> {
        match &self.access {
            PreviewGateAccess::Password { password_hash } => Some(password_hash),
            _ => None,
        }
    }
}

/// Outcome of looking up a sandbox for preview auth.
#[derive(Debug, Clone)]
pub enum PreviewSandboxLookup {
    /// Sandbox exists and is not destroyed.
    Found(Arc<PreviewGate>),
    /// Sandbox does not exist, is destroyed, or could not be loaded.
    NotFound,
}

impl PreviewSandboxLookup {
    pub fn gate(&self) -> Option<&PreviewGate> {
        match self {
            PreviewSandboxLookup::Found(gate) => Some(gate),
            PreviewSandboxLookup::NotFound => None,
        }
    }

    /// The password hash when the sandbox is in `password` access.
    pub fn password_hash(&self) -> Option<&str> {
        self.gate().and_then(PreviewGate::password_hash)
    }
}

/// Load a sandbox's preview gate by the hex suffix of its public id.
///
/// `"stopped"` (paused) sandboxes still resolve so the gateway can surface
/// a 502 from the dev-server side rather than a 404 from the auth side.
pub async fn lookup_sandbox(
    db: &Arc<DbConnection>,
    public_id_suffix: &str,
) -> PreviewSandboxLookup {
    use sea_orm::{ColumnTrait, QueryFilter};
    use temps_entities::sandboxes;

    // The DB stores the full `sbx_<hex>` public_id; rebuild it here.
    let full_public_id = format!("sbx_{}", public_id_suffix);
    match sandboxes::Entity::find()
        .filter(sandboxes::Column::PublicId.eq(full_public_id.clone()))
        .one(db.as_ref())
        .await
    {
        Ok(Some(row)) if row.status == "destroyed" => PreviewSandboxLookup::NotFound,
        Ok(Some(row)) => PreviewSandboxLookup::Found(Arc::new(PreviewGate::from_row(row))),
        Ok(None) => {
            debug!(
                public_id = %full_public_id,
                "preview-auth: sandbox not found"
            );
            PreviewSandboxLookup::NotFound
        }
        Err(e) => {
            warn!(
                public_id = %full_public_id,
                error = %e,
                "preview-auth: failed to load sandbox"
            );
            PreviewSandboxLookup::NotFound
        }
    }
}

/// The body of the 403 for a client outside a sandbox's preview allow-list:
/// the address the proxy saw and how to change the list.
pub fn ip_denied_message(sandbox_hex: &str, client_ip: Option<IpAddr>) -> String {
    let seen = match client_ip {
        Some(ip) => format!("your address {} is not on it", ip.to_canonical()),
        None => "the proxy could not determine your address".to_string(),
    };
    format!(
        "This preview of sandbox sbx_{sandbox_hex} only accepts requests from its IP \
         allow-list, and {seen}.\n\
         To change the list, edit Preview access on the sandbox's page in the Temps \
         console, or call PUT /v1/sandboxes/sbx_{sandbox_hex}/preview-access with the \
         addresses or CIDR ranges to allow (an empty list allows every address).\n"
    )
}

/// The body of the 403 for a `password` sandbox with no password stored.
pub fn password_missing_message(sandbox_hex: &str) -> String {
    format!(
        "This preview of sandbox sbx_{sandbox_hex} requires a password, but none is \
         set, so it is not served.\n\
         Set one on the sandbox's page in the Temps console, or with \
         PUT /v1/sandboxes/sbx_{sandbox_hex}/preview-password.\n"
    )
}

/// The body of the 401 a `temps_login` sandbox answers a request that is
/// not a page load with (a fetch, a websocket, an API client): it is not
/// redirected, since it could not follow a login page.
pub fn temps_login_required_message(sandbox_hex: &str) -> String {
    format!(
        "This preview of sandbox sbx_{sandbox_hex} requires signing in to Temps.\n\
         Open it in a browser to sign in; only page loads are sent to the login.\n"
    )
}

/// The body of the 403 a `temps_login` sandbox answers a page load with when
/// the instance has no external URL to send the visitor to.
pub fn temps_login_unconfigured_message(sandbox_hex: &str) -> String {
    format!(
        "This preview of sandbox sbx_{sandbox_hex} requires signing in to Temps, but \
         this Temps instance has no external URL configured, so the proxy cannot send \
         you to the login page.\n\
         An administrator can set the external URL in the Temps console settings. \
         Alternatively set a preview password (PUT /v1/sandboxes/sbx_{sandbox_hex}/preview-password) \
         or change the access with PUT /v1/sandboxes/sbx_{sandbox_hex}/preview-access.\n"
    )
}

/// Whether a request is a browser loading a page, which a Temps-login
/// challenge may redirect to the console. Fetches, websockets and API
/// clients get a 401 instead: a redirect to an HTML login page is useless
/// to them, and following it from a subresource would loop.
///
/// `Sec-Fetch-Mode` decides when the browser sends it; otherwise a `GET`
/// or `HEAD` that accepts `text/html` counts as a page load.
pub fn is_page_navigation(
    method: &str,
    sec_fetch_mode: Option<&str>,
    accept: Option<&str>,
    is_websocket: bool,
) -> bool {
    if is_websocket || !(method == "GET" || method == "HEAD") {
        return false;
    }
    if let Some(mode) = sec_fetch_mode {
        return mode.trim().eq_ignore_ascii_case("navigate");
    }
    accept.is_some_and(|accept| {
        accept.split(',').any(|media| {
            media
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/html"))
        })
    })
}

/// `cookie_header` without any `name` cookie, or `None` when it carries
/// none, which is the common case: nothing to rewrite, nothing allocated.
/// `Some("")` means no cookie is left and the header should be removed.
pub fn cookie_header_without(cookie_header: &str, name: &str) -> Option<String> {
    cookie_header_without_matching(cookie_header, |key| key == name)
}

/// `cookie_header` without the preview credentials a sandbox must never
/// see: the Temps-login session grant and every preview-password cookie
/// (`temps_preview_sbx_*`), whichever sandbox it unlocks. On plain HTTP
/// the password cookie is scoped to the whole preview domain, so a browser
/// sends sandbox A's to sandbox B; B's owner could otherwise replay it
/// against A. `None` when there is nothing to strip.
pub fn cookie_header_without_preview_credentials(cookie_header: &str) -> Option<String> {
    cookie_header_without_matching(cookie_header, |key| {
        key == crate::ingress::PREVIEW_LOGIN_COOKIE_NAME
            || key.starts_with(PREVIEW_SANDBOX_COOKIE_PREFIX)
    })
}

fn cookie_header_without_matching(
    cookie_header: &str,
    strip: impl Fn(&str) -> bool,
) -> Option<String> {
    let named = |pair: &str| {
        pair.trim()
            .split_once('=')
            .is_some_and(|(key, _)| strip(key))
    };
    if !cookie_header.split(';').any(named) {
        return None;
    }
    Some(
        cookie_header
            .split(';')
            .filter(|pair| !named(pair) && !pair.trim().is_empty())
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// TTL for sandbox lookup cache entries (found and not found alike).
///
/// A 30-second window is acceptable because password rotation already
/// invalidates cookies cryptographically (the cookie payload contains a
/// SHA-256 fingerprint of the argon2 PHC hash — see `verify_preview_cookie_subject`).
/// A change of access mode or allow-list takes effect within this window
/// on each proxy process.
const SANDBOX_LOOKUP_CACHE_TTL: Duration = Duration::from_secs(30);

/// Maximum number of sandbox lookup results to cache concurrently.
const SANDBOX_LOOKUP_CACHE_MAX_CAPACITY: u64 = 10_000;

/// In-memory cache of [`PreviewGate`]s on the proxy hot path.
///
/// Every request to a `ws-<hex>-<port>.<preview_domain>` host previously
/// issued a `SELECT` against the `sandboxes` table. This cache eliminates
/// that query for the common case of a sandbox the proxy has seen recently,
/// and parses the IP allow-list once per fill instead of once per request.
///
/// Both found and `NotFound` are cached. Caching `NotFound` is important
/// for sandboxes that no longer exist — without it, repeated requests keep
/// hitting Postgres even for destroyed sandboxes.
///
/// # Password rotation
///
/// Password rotation invalidates existing preview cookies immediately and
/// cryptographically: each cookie payload encodes a SHA-256 fingerprint of
/// the argon2 PHC hash (see [`verify_preview_cookie_subject`]). A stale
/// cache entry (holding the old hash) causes at most a 30-second window where
/// new login POSTs verify against the old hash — all existing cookies are
/// unaffected because the fingerprint in the cookie no longer matches.
pub struct SandboxLookupCache {
    db: Arc<DbConnection>,
    /// `sandbox_hex → PreviewSandboxLookup`. TTL 30 s, cap 10 k.
    cache: Cache<String, PreviewSandboxLookup>,
}

impl SandboxLookupCache {
    /// Create a new [`SandboxLookupCache`] with the production 30-second TTL.
    pub fn new(db: Arc<DbConnection>) -> Self {
        let cache = Cache::builder()
            .max_capacity(SANDBOX_LOOKUP_CACHE_MAX_CAPACITY)
            .time_to_live(SANDBOX_LOOKUP_CACHE_TTL)
            .build();
        Self { db, cache }
    }

    /// Internal constructor for tests — accepts an explicit TTL.
    #[cfg(test)]
    fn new_with_ttl(db: Arc<DbConnection>, ttl: Duration) -> Self {
        let cache = Cache::builder()
            .max_capacity(SANDBOX_LOOKUP_CACHE_MAX_CAPACITY)
            .time_to_live(ttl)
            .build();
        Self { db, cache }
    }

    /// Seed an entry without a database round trip.
    #[cfg(test)]
    async fn seed(&self, hex: &str, lookup: PreviewSandboxLookup) {
        self.cache.insert(hex.to_string(), lookup).await;
    }

    #[cfg(test)]
    pub(crate) async fn seed_public_local(&self, hex: &str) {
        self.seed(
            hex,
            PreviewSandboxLookup::Found(Arc::new(PreviewGate {
                sandbox_id: 42,
                on_worker: false,
                allowed: Vec::new(),
                restricted: false,
                access: PreviewGateAccess::Public,
                public: temps_workload::CompiledPublicAccess::default(),
                status: "running".into(),
            })),
        )
        .await;
    }

    /// A running sandbox on this host that asks for a password.
    #[cfg(test)]
    pub(crate) async fn seed_password_local(&self, hex: &str, password_hash: &str) {
        self.seed(
            hex,
            PreviewSandboxLookup::Found(Arc::new(PreviewGate {
                sandbox_id: 42,
                on_worker: false,
                allowed: Vec::new(),
                restricted: false,
                access: PreviewGateAccess::Password {
                    password_hash: password_hash.to_string(),
                },
                public: temps_workload::CompiledPublicAccess::default(),
                status: "running".into(),
            })),
        )
        .await;
    }

    /// Look up a sandbox by its hex suffix, using the in-memory cache.
    ///
    /// Both hit and miss results are cached so repeated requests for the same
    /// sandbox — including non-existent ones — never amplify into DB load.
    pub async fn lookup(&self, hex: &str) -> PreviewSandboxLookup {
        let key = hex.to_string();

        // Fast path: previous lookup already resolved this hex.
        if let Some(cached) = self.cache.get(&key).await {
            debug!(hex, "sandbox-lookup cache hit (skipping DB)");
            return cached;
        }

        // Cache miss: query the database.
        let result = lookup_sandbox(&self.db, hex).await;
        debug!(
            hex,
            found = result.gate().is_some(),
            on_worker = result.gate().is_some_and(|gate| gate.on_worker),
            "sandbox DB lookup; caching result"
        );
        self.cache.insert(key, result.clone()).await;
        result
    }

    /// Bypass a possibly stale entry and replace it with the current
    /// database value. Used after a presented password cookie fails the
    /// cached fingerprint check, and for a Temps-login exchange, so the
    /// normal authenticated hot path remains cache-only while freshly
    /// rotated or switched sandboxes work immediately.
    pub async fn lookup_fresh(&self, hex: &str) -> PreviewSandboxLookup {
        let result = lookup_sandbox(&self.db, hex).await;
        self.cache.insert(hex.to_string(), result.clone()).await;
        result
    }

    /// Validate a share-link grant and return the current password hash used
    /// to mint the preview cookie.
    ///
    /// Random or malformed public input is rejected by authenticated envelope
    /// validation before the uncached lookup. A cryptographically valid grant
    /// then checks the fresh row so password rotation revokes it immediately.
    /// Only a sandbox in `password` access honours one.
    pub async fn verify_session_grant(
        &self,
        crypto: &CookieCrypto,
        grant: &str,
        hex: &str,
        now: SystemTime,
    ) -> Option<String> {
        if grant.is_empty() {
            return None;
        }
        let subject = format!("sbx_{hex}");
        if !validate_preview_session_grant_envelope(crypto, grant, &subject, now) {
            return None;
        }
        let fresh = self.lookup_fresh(hex).await;
        let password_hash = fresh.password_hash()?;
        verify_preview_session_grant(crypto, grant, &subject, password_hash, now)
            .then(|| password_hash.to_string())
    }
}

/// What [`check_preview_auth`] reads from a request.
#[derive(Clone, Copy)]
pub struct PreviewRequest<'a> {
    /// The request path, exactly as it arrived (still percent-encoded).
    /// Only a public rule reads it, and it is normalised before it is
    /// matched — see [`temps_workload::normalize_request_path`].
    pub path: &'a str,
    /// The client address, `None` when the proxy could not determine it:
    /// an allow-list then refuses the request.
    pub client_ip: Option<IpAddr>,
    /// Every `Cookie` header field, joined.
    pub cookie_header: Option<&'a str>,
    /// What a Temps-login session grant is checked against: the grant
    /// master key, revocations, this exact host and the time.
    pub grants: crate::ingress::GrantFacts<'a>,
}

impl PreviewRequest<'_> {
    /// The key the password limiter counts failures under. An unknown
    /// address shares one bucket rather than escaping the limit.
    fn limiter_ip(&self) -> IpAddr {
        self.client_ip
            .unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]))
    }
}

/// Run the preview access check for a parsed preview host.
///
/// The decision, in order:
///
/// 1. No such sandbox (or destroyed) → [`PreviewAuthOutcome::NotFound`].
/// 2. A non-empty IP allow-list that does not contain the client address,
///    or an unknown address → [`PreviewAuthOutcome::IpDenied`].
/// 3. A `public_access` rule naming this port, or this port and path →
///    Allow, whatever the access mode, or
///    [`PreviewAuthOutcome::NotRunning`] when the sandbox cannot serve it.
///    A request no rule names goes on to the access mode unchanged.
/// 4. `public` → Allow.
/// 5. `password`: rate limited → RateLimited; a valid
///    `temps_preview_sbx_<hex>` cookie → Allow; otherwise LoginRequired
///    (the caller redirects to the password form). With no hash stored →
///    PasswordMissing.
/// 6. `temps_login`: a valid `temps_preview_login` session grant for this
///    sandbox and host → Allow; otherwise TempsLoginRequired.
///
/// Note: this does NOT record a rate-limit failure for missing cookies —
/// only the login POST records failures (via [`PreviewAuthLimiter::record_failure`])
/// so GETs without a cookie don't lock users out after a browser refresh.
pub async fn check_preview_auth(
    cache: &SandboxLookupCache,
    crypto: &CookieCrypto,
    limiter: &PreviewAuthLimiter,
    host: PreviewHost,
    request: &PreviewRequest<'_>,
) -> PreviewAuthOutcome {
    let lookup = cache.lookup(&host.hex).await;
    let Some(gate) = lookup.gate() else {
        return PreviewAuthOutcome::NotFound { host };
    };
    let on_worker = gate.on_worker;
    if !gate.admits_ip(request.client_ip) {
        return PreviewAuthOutcome::IpDenied {
            host,
            client_ip: request.client_ip,
        };
    }
    // A port or path the owner named public: no cookie, no login, no
    // password. Nothing below this point changes for any other path.
    if gate.admits_public(host.port, request.path) {
        if !gate.is_serving() {
            let status = gate.status().to_string();
            return PreviewAuthOutcome::NotRunning { host, status };
        }
        debug!(
            sandbox = %host.hex,
            port = host.port,
            "preview-auth: a public rule admits this request"
        );
        return PreviewAuthOutcome::Allow { host, on_worker };
    }
    let stored_hash = match &gate.access {
        PreviewGateAccess::Public => return PreviewAuthOutcome::Allow { host, on_worker },
        PreviewGateAccess::PasswordMissing => return PreviewAuthOutcome::PasswordMissing { host },
        PreviewGateAccess::TempsLogin => {
            return if crate::ingress::preview_session_admits(
                request.cookie_header,
                gate.sandbox_id,
                &request.grants,
            ) {
                PreviewAuthOutcome::Allow { host, on_worker }
            } else {
                PreviewAuthOutcome::TempsLoginRequired {
                    sandbox_id: gate.sandbox_id,
                    host,
                }
            };
        }
        PreviewGateAccess::Password { password_hash } => {
            if limiter.is_blocked(request.limiter_ip(), &host.hex) {
                return PreviewAuthOutcome::RateLimited { host };
            }
            password_hash.as_str()
        }
    };

    let subject = format!("sbx_{}", host.hex);
    let cookie_name = format!("{}{}", PREVIEW_SANDBOX_COOKIE_PREFIX, host.hex);

    if let Some(header) = request.cookie_header {
        let values = extract_cookie_values(header, &cookie_name);
        if !values.is_empty() {
            let now = SystemTime::now();
            if values.iter().any(|value| {
                verify_preview_cookie_subject(crypto, value, &subject, stored_hash, now)
            }) {
                limiter.record_success(request.limiter_ip(), &host.hex);
                return PreviewAuthOutcome::Allow { host, on_worker };
            }

            // Password reconciliation can mint a cookie against a new hash
            // while another worker still holds the previous hash in its
            // short-lived lookup cache. Refresh only on fingerprint failure;
            // without this, a successful login can redirect straight back to
            // the password wall until that cache expires.
            let fresh = cache.lookup_fresh(&host.hex).await;
            if let Some(fresh_gate) = fresh.gate() {
                if let Some(password_hash) = fresh_gate.password_hash() {
                    if fresh_gate.admits_ip(request.client_ip)
                        && values.iter().any(|value| {
                            verify_preview_cookie_subject(
                                crypto,
                                value,
                                &subject,
                                password_hash,
                                now,
                            )
                        })
                    {
                        limiter.record_success(request.limiter_ip(), &host.hex);
                        return PreviewAuthOutcome::Allow {
                            host,
                            on_worker: fresh_gate.on_worker,
                        };
                    }
                }
            }

            debug!(
                sandbox = %host.hex,
                cookie_header_present = true,
                named_cookie_present = true,
                "preview-auth: presented cookie failed cached and fresh validation"
            );
        } else {
            debug!(
                sandbox = %host.hex,
                cookie_header_present = true,
                named_cookie_present = false,
                "preview-auth: preview cookie missing from Cookie header"
            );
        }
    } else {
        debug!(
            sandbox = %host.hex,
            cookie_header_present = false,
            named_cookie_present = false,
            "preview-auth: request has no Cookie header"
        );
    }

    PreviewAuthOutcome::LoginRequired { host }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_fingerprint_differs_for_different_hashes() {
        let hash_a = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let hash_b = "$argon2id$v=19$m=19456,t=2,p=1$BBBBBBBBBBBBBBBBBBBBBB$BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
        assert_ne!(hash_fingerprint(hash_a), hash_fingerprint(hash_b));
        assert_eq!(hash_fingerprint(hash_a), hash_fingerprint(hash_a));
        assert_eq!(hash_fingerprint(hash_a).len(), 16);
    }

    #[test]
    fn secure_preview_cookie_is_available_to_the_owner_iframe() {
        let cookie = build_set_cookie_sandbox("abc", "opaque", "preview.example.com", true);
        assert!(cookie.contains("; Secure; SameSite=None; Partitioned;"));
        assert!(!cookie.contains("Domain="));
    }

    #[test]
    fn http_preview_cookie_retains_local_lax_behavior() {
        let cookie = build_set_cookie_sandbox("abc", "opaque", "localho.st", false);
        assert!(cookie.contains("; SameSite=Lax;"));
        assert!(cookie.contains("Domain=.localho.st"));
        assert!(!cookie.contains("Secure"));
        assert!(!cookie.contains("Partitioned"));
    }

    #[test]
    fn duplicate_cookie_names_are_all_preserved_for_validation() {
        let values = extract_cookie_values(
            "other=1; temps_preview_sbx_abc=stale; temps_preview_sbx_abc=fresh",
            "temps_preview_sbx_abc",
        );
        assert_eq!(values, vec!["stale", "fresh"]);
    }

    #[test]
    fn split_cookie_header_fields_preserve_every_duplicate_candidate() {
        let combined = combine_cookie_header_values([
            "temps_preview_sbx_abc=stale",
            "other=1; temps_preview_sbx_abc=fresh",
        ])
        .unwrap();
        assert_eq!(
            extract_cookie_values(&combined, "temps_preview_sbx_abc"),
            vec!["stale", "fresh"]
        );
        assert!(combine_cookie_header_values(std::iter::empty()).is_none());
    }

    #[test]
    fn preview_cookie_is_reused_until_it_enters_refresh_window() {
        let crypto = CookieCrypto::new("default-32-byte-key-for-testing!").unwrap();
        let issued_at = UNIX_EPOCH + Duration::from_secs(10_000);
        let subject = "sbx_7702c56bfb804b49";
        let password_hash = "current-password-hash";
        let cookie =
            encode_preview_cookie_subject(&crypto, subject, password_hash, issued_at).unwrap();
        let cookie_name = "temps_preview_sbx_7702c56bfb804b49";
        let header = format!("{cookie_name}={cookie}");

        assert!(!preview_cookie_needs_refresh(
            &crypto,
            Some(&header),
            cookie_name,
            subject,
            password_hash,
            issued_at,
        ));
        assert!(preview_cookie_needs_refresh(
            &crypto,
            Some(&header),
            cookie_name,
            subject,
            password_hash,
            issued_at + PREVIEW_COOKIE_TTL - PREVIEW_COOKIE_REFRESH_WINDOW,
        ));
        assert!(preview_cookie_needs_refresh(
            &crypto,
            Some(&header),
            cookie_name,
            subject,
            password_hash,
            issued_at + PREVIEW_COOKIE_TTL + Duration::from_secs(1),
        ));
    }

    #[test]
    fn platform_session_grant_is_scoped_and_expires() {
        let crypto = CookieCrypto::new("default-32-byte-key-for-testing!").unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let password_hash = "argon2-current";
        let (grant, _) = encode_preview_session_grant(
            &crypto,
            "sbx_7702c56bfb804b49",
            password_hash,
            PREVIEW_SESSION_GRANT_TTL,
            now,
        )
        .unwrap();

        assert!(verify_preview_session_grant(
            &crypto,
            &grant,
            "sbx_7702c56bfb804b49",
            password_hash,
            now
        ));
        assert!(!verify_preview_session_grant(
            &crypto,
            &grant,
            "sbx_c5d8e38f791dbc40",
            password_hash,
            now
        ));
        assert!(!verify_preview_session_grant(
            &crypto,
            &grant,
            "sbx_7702c56bfb804b49",
            password_hash,
            now + PREVIEW_SESSION_GRANT_TTL + Duration::from_secs(1)
        ));
        assert!(!verify_preview_session_grant(
            &crypto,
            &grant,
            "sbx_7702c56bfb804b49",
            "argon2-rotated",
            now
        ));
    }

    #[test]
    fn preview_request_group_key_differs_for_different_sandboxes() {
        let a = PreviewHost {
            hex: "7702c56bfb804b49".into(),
            port: 3000,
        };
        let b = PreviewHost {
            hex: "c5d8e38f791dbc40".into(),
            port: 3000,
        };
        assert_ne!(
            preview_request_group_key(&a, "request-1"),
            preview_request_group_key(&b, "request-1")
        );
    }

    #[test]
    fn preview_request_group_key_differs_for_different_ports_same_sandbox() {
        // Same sandbox, two different exposed ports (e.g. HMR websocket vs.
        // the app's own HTTP port) must not share a pooled connection.
        let http = PreviewHost {
            hex: "7702c56bfb804b49".into(),
            port: 3000,
        };
        let ws = PreviewHost {
            hex: "7702c56bfb804b49".into(),
            port: 3001,
        };
        assert_ne!(
            preview_request_group_key(&http, "request-1"),
            preview_request_group_key(&ws, "request-1")
        );
    }

    #[test]
    fn preview_request_group_key_is_unique_per_request_and_stable_for_retry() {
        let a = PreviewHost {
            hex: "7702c56bfb804b49".into(),
            port: 3000,
        };
        let a2 = PreviewHost {
            hex: "7702c56bfb804b49".into(),
            port: 3000,
        };
        let first = preview_request_group_key(&a, "request-1");
        assert_eq!(first, preview_request_group_key(&a2, "request-1"));
        assert_ne!(first, preview_request_group_key(&a, "request-2"));
    }

    #[test]
    fn parse_preview_host_accepts_sandbox_hex() {
        let h = parse_preview_host("ws-7702c56bfb804b49-3000.localho.st", "localho.st").unwrap();
        assert_eq!(h.hex, "7702c56bfb804b49");
        assert_eq!(h.port, 3000);
    }

    #[test]
    fn parse_preview_host_lowercases_sandbox_hex() {
        let h = parse_preview_host("ws-7702C56BFB804B49-3000.localho.st", "localho.st").unwrap();
        assert_eq!(h.hex, "7702c56bfb804b49");
    }

    #[test]
    fn parse_preview_host_strips_wildcard_prefix() {
        let h = parse_preview_host(
            "ws-7702c56bfb804b49-8080.preview.example.com",
            "*.preview.example.com",
        )
        .unwrap();
        assert_eq!(h.hex, "7702c56bfb804b49");
        assert_eq!(h.port, 8080);
    }

    #[test]
    fn parse_preview_host_strips_request_port() {
        let h =
            parse_preview_host("ws-7702c56bfb804b49-3000.localho.st:8443", "localho.st").unwrap();
        assert_eq!(h.hex, "7702c56bfb804b49");
        assert_eq!(h.port, 3000);
    }

    #[test]
    fn parse_preview_host_rejects_wrong_hex_length() {
        // 15 chars, 17 chars: must be exactly 16.
        assert!(parse_preview_host("ws-7702c56bfb804b4-3000.localho.st", "localho.st").is_none());
        assert!(parse_preview_host("ws-7702c56bfb804b49a-3000.localho.st", "localho.st").is_none());
    }

    #[test]
    fn parse_preview_host_rejects_non_hex_mixed_label() {
        assert!(parse_preview_host("ws-gggggggggggggggg-3000.localho.st", "localho.st").is_none());
    }

    #[test]
    fn parse_preview_host_rejects_digit_only_label() {
        // Legacy workspace URLs used pure-digit labels; the sandbox-only
        // parser must reject them. (16 digits would also fail the hex check
        // — digits are valid hex — so test with non-16-length to be explicit.)
        assert!(parse_preview_host("ws-14-3000.localho.st", "localho.st").is_none());
    }

    #[test]
    fn parse_preview_host_rejects_wrong_domain() {
        assert!(parse_preview_host("ws-7702c56bfb804b49-3000.example.org", "localho.st").is_none());
    }

    #[test]
    fn parse_preview_host_rejects_missing_prefix() {
        assert!(parse_preview_host("foo-7702c56bfb804b49-3000.localho.st", "localho.st").is_none());
    }

    #[test]
    fn parse_preview_host_rejects_zero_port() {
        assert!(parse_preview_host("ws-7702c56bfb804b49-0.localho.st", "localho.st").is_none());
    }

    #[test]
    fn rate_limiter_trips_after_max_failures() {
        let limiter = PreviewAuthLimiter::new();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            assert!(!limiter.is_blocked(ip, "abc"));
            limiter.record_failure(ip, "abc");
        }
        assert!(limiter.is_blocked(ip, "abc"));
    }

    /// A sandbox login takes its attempt before the password is checked:
    /// the window's allowance is admitted, then nothing, for that address
    /// and sandbox only, until a right password clears it.
    #[test]
    fn sandbox_login_attempts_are_admitted_up_to_the_allowance() {
        let limiter = PreviewAuthLimiter::new();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            assert!(limiter.try_admit_sandbox_login(ip, "abc"));
        }
        assert!(!limiter.try_admit_sandbox_login(ip, "abc"));
        assert!(limiter.is_blocked(ip, "abc"));

        // Another sandbox, and another address, have their own allowance.
        assert!(limiter.try_admit_sandbox_login(ip, "def"));
        let other: IpAddr = "127.0.0.2".parse().unwrap();
        assert!(limiter.try_admit_sandbox_login(other, "abc"));

        limiter.record_success(ip, "abc");
        assert!(limiter.try_admit_sandbox_login(ip, "abc"));
    }

    /// A password that failed against the cached hash is checked again only
    /// against a different current hash.
    #[test]
    fn only_a_changed_hash_is_checked_again() {
        assert_eq!(hash_to_recheck("old", Some("new")), Some("new"));
        assert_eq!(hash_to_recheck("same", Some("same")), None);
        assert_eq!(hash_to_recheck("old", None), None);
    }

    #[test]
    fn rate_limiter_resets_on_success() {
        let limiter = PreviewAuthLimiter::new();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(ip, "abc");
        }
        assert!(limiter.is_blocked(ip, "abc"));
        limiter.record_success(ip, "abc");
        assert!(!limiter.is_blocked(ip, "abc"));
    }

    #[test]
    fn password_wall_admission_is_counted_before_the_guess() {
        let limiter = PreviewAuthLimiter::new();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..MAX_FAILURES {
            assert!(limiter.try_admit_password_wall(ip, 7));
        }
        // The attempt after the window's allowance is refused even though
        // no failure was ever recorded separately.
        assert!(!limiter.try_admit_password_wall(ip, 7));
        // Another environment and another address are independent.
        assert!(limiter.try_admit_password_wall(ip, 8));
        assert!(limiter.try_admit_password_wall("127.0.0.2".parse().unwrap(), 7));
        // A sandbox label that spells the same digits is a different key.
        assert!(!limiter.is_blocked(ip, "7"));
        limiter.clear_password_wall(ip, 7);
        assert!(limiter.try_admit_password_wall(ip, 7));
    }

    #[test]
    fn password_wall_admission_holds_under_concurrent_guesses() {
        use std::sync::Arc;
        let limiter = Arc::new(PreviewAuthLimiter::new());
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let admitted = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let limiter = Arc::clone(&limiter);
                let admitted = Arc::clone(&admitted);
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        if limiter.try_admit_password_wall(ip, 1) {
                            admitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(
            admitted.load(std::sync::atomic::Ordering::Relaxed),
            MAX_FAILURES,
            "exactly the window's allowance is admitted across threads"
        );
    }

    #[test]
    fn rate_limiter_is_bounded_under_flood() {
        // Spray far more unique (ip, hex) pairs than the cap allows.
        let limiter = PreviewAuthLimiter::new();
        let attacker_count = MAX_TRACKED_ENTRIES + 5_000;
        for i in 0..attacker_count {
            let octet_a = ((i >> 16) & 0xff) as u8;
            let octet_b = ((i >> 8) & 0xff) as u8;
            let octet_c = (i & 0xff) as u8;
            let ip: IpAddr = format!("10.{}.{}.{}", octet_a, octet_b, octet_c)
                .parse()
                .unwrap();
            limiter.record_failure(ip, &format!("hex{:08x}", i % 1024));
        }
        assert!(
            limiter.failures.len() <= MAX_TRACKED_ENTRIES,
            "limiter grew beyond cap: {}",
            limiter.failures.len()
        );
    }

    #[test]
    fn rate_limiter_hard_cap_holds_during_concurrent_flood() {
        let limiter = Arc::new(PreviewAuthLimiter::new());
        let worker_count = 8;
        let attempts_per_worker = (MAX_TRACKED_ENTRIES / worker_count) + 512;

        std::thread::scope(|scope| {
            for worker in 0..worker_count {
                let limiter = Arc::clone(&limiter);
                scope.spawn(move || {
                    for attempt in 0..attempts_per_worker {
                        let index = worker * attempts_per_worker + attempt;
                        let ip = IpAddr::V4(std::net::Ipv4Addr::new(
                            10,
                            ((index >> 16) & 0xff) as u8,
                            ((index >> 8) & 0xff) as u8,
                            (index & 0xff) as u8,
                        ));
                        limiter.record_failure(ip, &format!("hex{index:08x}"));
                    }
                });
            }
        });

        assert!(
            limiter.failures.len() <= MAX_TRACKED_ENTRIES,
            "concurrent admission grew beyond cap: {}",
            limiter.failures.len()
        );
    }

    // -----------------------------------------------------------------------
    // SandboxLookupCache tests
    // -----------------------------------------------------------------------

    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_entities::ingress_mode::SandboxPreviewAccess;
    use temps_entities::sandboxes;
    use temps_workload_ingress::grant::{self, GrantKey, GrantUse, Revocations};

    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    /// Build a minimal sandboxes::Model for use in MockDatabase results: in
    /// `password` access when it has a hash, `public` otherwise.
    fn sandbox_model(
        public_id: &str,
        status: &str,
        password_hash: Option<&str>,
    ) -> sandboxes::Model {
        let now = Utc::now();
        sandboxes::Model {
            id: 1,
            node_id: None,
            public_id: public_id.to_string(),
            user_id: Some(1),
            agent_run_id: None,
            name: "test-sandbox".to_string(),
            status: status.to_string(),
            image: Some("ubuntu:22.04".to_string()),
            work_dir: "/workspace".to_string(),
            timeout_secs: 3600,
            metadata: None,
            backend: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            preview_password_hash: password_hash.map(|s| s.to_string()),
            preview_password_hint: None,
            preview_access: if password_hash.is_some() {
                SandboxPreviewAccess::Password
            } else {
                SandboxPreviewAccess::Public
            },
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
            lifecycle: "ephemeral".to_string(),
            project_id: None,
            source_repo_url: None,
        }
    }

    /// Invalid public input must not amplify into an uncached database query.
    #[tokio::test]
    async fn random_grant_is_rejected_before_a_fresh_database_lookup() {
        // No query result is queued. MockDatabase would fail the test if the
        // invalid public input reached lookup_fresh.
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();
        let cache = SandboxLookupCache::new(Arc::new(db));
        let crypto = CookieCrypto::new("default-32-byte-key-for-testing!").unwrap();

        assert!(cache
            .verify_session_grant(
                &crypto,
                "random-public-input",
                "7702c56bfb804b49",
                UNIX_EPOCH + Duration::from_secs(1_000),
            )
            .await
            .is_none());
    }

    #[tokio::test]
    async fn session_grant_uses_fresh_hash_and_rejects_a_rotated_password() {
        let current_hash = "argon2-after-rotation";
        let model = sandbox_model("sbx_7702c56bfb804b49", "running", Some(current_hash));
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![model.clone()], vec![model]])
            .into_connection();
        let cache = SandboxLookupCache::new(Arc::new(db));
        let crypto = CookieCrypto::new("default-32-byte-key-for-testing!").unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let (stale_grant, _) = encode_preview_session_grant(
            &crypto,
            "sbx_7702c56bfb804b49",
            "argon2-before-rotation",
            PREVIEW_SESSION_GRANT_TTL,
            now,
        )
        .unwrap();
        let (current_grant, _) = encode_preview_session_grant(
            &crypto,
            "sbx_7702c56bfb804b49",
            current_hash,
            PREVIEW_SESSION_GRANT_TTL,
            now,
        )
        .unwrap();

        assert!(cache
            .verify_session_grant(&crypto, &stale_grant, "7702c56bfb804b49", now,)
            .await
            .is_none());
        assert_eq!(
            cache
                .verify_session_grant(&crypto, &current_grant, "7702c56bfb804b49", now,)
                .await
                .as_deref(),
            Some(current_hash)
        );
    }

    /// A share-link grant only opens a sandbox in `password` access: once
    /// it is switched to a Temps login, the grant minted against the
    /// still-stored hash no longer works.
    #[tokio::test]
    async fn a_share_link_grant_needs_password_access() {
        let model = sandboxes::Model {
            preview_access: SandboxPreviewAccess::TempsLogin,
            ..sandbox_model("sbx_7702c56bfb804b49", "running", Some("argon2-current"))
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![model]])
            .into_connection();
        let cache = SandboxLookupCache::new(Arc::new(db));
        let crypto = CookieCrypto::new("default-32-byte-key-for-testing!").unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let (grant, _) = encode_preview_session_grant(
            &crypto,
            "sbx_7702c56bfb804b49",
            "argon2-current",
            PREVIEW_SESSION_GRANT_TTL,
            now,
        )
        .unwrap();
        assert!(cache
            .verify_session_grant(&crypto, &grant, "7702c56bfb804b49", now)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn sandbox_cache_hit_avoids_second_db_call() {
        let model = sandbox_model("sbx_7702c56bfb804b49", "running", Some(HASH));

        // Exactly ONE result queued — a second DB call would panic.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![model]])
            .into_connection();

        let cache = SandboxLookupCache::new(Arc::new(db));

        // First call: cache miss → 1 DB query.
        let first = cache.lookup("7702c56bfb804b49").await;
        assert_eq!(first.password_hash(), Some(HASH), "{first:?}");

        // Second call: cache hit → 0 DB queries (MockDatabase would panic if queried).
        let second = cache.lookup("7702c56bfb804b49").await;
        assert_eq!(second.password_hash(), Some(HASH), "{second:?}");
    }

    /// A sandbox on a worker node is gated exactly like one on the control
    /// plane, and the gate remembers where it runs so the proxy can hand
    /// its previews to the worker relay.
    #[tokio::test]
    async fn worker_node_sandboxes_are_gated_like_local_ones_and_marked() {
        let on_worker = |password: Option<&str>| sandboxes::Model {
            node_id: Some(3),
            ..sandbox_model("sbx_aabbccdd11223344", "running", password)
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![
                    vec![on_worker(None)],
                    vec![on_worker(Some(HASH))],
                    vec![sandbox_model("sbx_aabbccdd11223344", "running", None)],
                    vec![on_worker(None)],
                ])
                .into_connection(),
        );

        let open = lookup_sandbox(&db, "aabbccdd11223344").await;
        let gate = open.gate().expect("found");
        assert_eq!(gate.access, PreviewGateAccess::Public);
        assert!(gate.on_worker);
        let protected = lookup_sandbox(&db, "aabbccdd11223344").await;
        assert_eq!(protected.password_hash(), Some(HASH));
        assert!(protected.gate().is_some_and(|gate| gate.on_worker));
        let local = lookup_sandbox(&db, "aabbccdd11223344").await;
        assert!(local.gate().is_some_and(|gate| !gate.on_worker));

        // Authentication and routing read one cache entry: one query.
        let cache = SandboxLookupCache::new(db);
        let outcome = check_preview_auth(
            &cache,
            &test_crypto(),
            &PreviewAuthLimiter::new(),
            preview_host(),
            &request(Some(ip("203.0.113.9")), None, &Revocations::default(), T0),
        )
        .await;
        assert!(
            matches!(
                outcome,
                PreviewAuthOutcome::Allow {
                    on_worker: true,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    /// A destroyed sandbox resolves to NotFound, like a missing one.
    #[tokio::test]
    async fn destroyed_sandboxes_are_not_found() {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![sandbox_model(
                    "sbx_aabbccdd11223344",
                    "destroyed",
                    None,
                )]])
                .into_connection(),
        );
        assert!(matches!(
            lookup_sandbox(&db, "aabbccdd11223344").await,
            PreviewSandboxLookup::NotFound
        ));
    }

    /// A missing sandbox resolves to NotFound which is also cached so repeated
    /// requests for non-existent sandboxes don't amplify into DB load.
    #[tokio::test]
    async fn sandbox_cache_caches_not_found() {
        // ONE empty result — second query would panic.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<sandboxes::Model>::new()])
            .into_connection();

        let cache = SandboxLookupCache::new(Arc::new(db));

        let first = cache.lookup("deadbeef01234567").await;
        assert!(
            matches!(first, PreviewSandboxLookup::NotFound),
            "expected NotFound, got {:?}",
            first
        );

        // Second call served from cache, no DB query.
        let second = cache.lookup("deadbeef01234567").await;
        assert!(matches!(second, PreviewSandboxLookup::NotFound));
    }

    /// After the TTL expires the cache retries the DB.
    #[tokio::test]
    async fn sandbox_cache_retries_after_ttl_expiry() {
        // Two results queued: first=NotFound, second=password-protected.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![
                Vec::<sandboxes::Model>::new(), // first call: not found
                vec![sandbox_model("sbx_aabbccdd11223344", "running", Some(HASH))], // second call after TTL
            ])
            .into_connection();

        // Very short TTL so we can expire it in the test.
        let cache = SandboxLookupCache::new_with_ttl(Arc::new(db), Duration::from_millis(1));

        let first = cache.lookup("aabbccdd11223344").await;
        assert!(matches!(first, PreviewSandboxLookup::NotFound));

        // Wait for TTL to expire.
        tokio::time::sleep(Duration::from_millis(10)).await;

        // Second call after expiry — DB queried again.
        let second = cache.lookup("aabbccdd11223344").await;
        assert_eq!(
            second.password_hash(),
            Some(HASH),
            "expected password access after TTL expiry, got {second:?}"
        );
    }

    // -----------------------------------------------------------------------
    // The access decision
    // -----------------------------------------------------------------------

    const T0: u64 = 1_800_000_000;
    const MASTER: [u8; 32] = [7u8; 32];
    const HEX: &str = "aabbccdd11223344";
    const HOST: &str = "ws-aabbccdd11223344-3000.preview.example.test";

    fn test_crypto() -> CookieCrypto {
        CookieCrypto::new("0123456789abcdef0123456789abcdef").expect("crypto")
    }

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("ip literal")
    }

    fn preview_host() -> PreviewHost {
        parse_preview_host(HOST, "preview.example.test").expect("preview host")
    }

    fn request<'a>(
        client_ip: Option<IpAddr>,
        cookie_header: Option<&'a str>,
        revocations: &'a Revocations,
        now_secs: u64,
    ) -> PreviewRequest<'a> {
        request_for("/", client_ip, cookie_header, revocations, now_secs)
    }

    /// [`request`] for a specific path. Only the public-access rules read
    /// the path, so every other test uses `/`.
    fn request_for<'a>(
        path: &'a str,
        client_ip: Option<IpAddr>,
        cookie_header: Option<&'a str>,
        revocations: &'a Revocations,
        now_secs: u64,
    ) -> PreviewRequest<'a> {
        PreviewRequest {
            path,
            client_ip,
            cookie_header,
            grants: crate::ingress::GrantFacts {
                master: &MASTER,
                revocations,
                host: Some(HOST),
                now_secs,
            },
        }
    }

    fn gate_row(
        access: SandboxPreviewAccess,
        password_hash: Option<&str>,
        allowed_cidrs: &[&str],
    ) -> sandboxes::Model {
        sandboxes::Model {
            id: 42,
            preview_access: access,
            preview_password_hash: password_hash.map(str::to_string),
            preview_allowed_cidrs: allowed_cidrs.iter().map(|c| c.to_string()).collect(),
            ..sandbox_model("sbx_aabbccdd11223344", "running", None)
        }
    }

    /// A cache already holding `row`'s gate, over a database with nothing
    /// queued: any query (a fresh lookup) reads as not found.
    async fn seeded(row: sandboxes::Model) -> SandboxLookupCache {
        let cache = SandboxLookupCache::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        ));
        cache
            .seed(
                HEX,
                PreviewSandboxLookup::Found(Arc::new(PreviewGate::from_row(row))),
            )
            .await;
        cache
    }

    /// A `temps_preview_login` session grant cookie for sandbox 42 on HOST.
    fn login_cookie(sandbox_id: i32, host: &str, grant_id: i64, expires_at: u64) -> String {
        let owner = crate::ingress::sandbox_owner(sandbox_id);
        let token = grant::mint(
            &GrantKey::derive(&MASTER, owner),
            &grant::GrantClaims {
                grant_id,
                usage: GrantUse::Session,
                owner,
                host,
                permission: SandboxPreviewAccess::LOGIN_PERMISSION,
                user_id: 4,
                expires_at,
            },
        )
        .expect("mint");
        format!("theme=dark; temps_preview_login={token}")
    }

    async fn decide(
        row: sandboxes::Model,
        client_ip: Option<IpAddr>,
        cookie_header: Option<&str>,
        revocations: &Revocations,
    ) -> PreviewAuthOutcome {
        let cache = seeded(row).await;
        check_preview_auth(
            &cache,
            &test_crypto(),
            &PreviewAuthLimiter::new(),
            preview_host(),
            &request(client_ip, cookie_header, revocations, T0),
        )
        .await
    }

    #[test]
    fn a_gate_reads_the_mode_and_parses_the_allow_list_once() {
        use SandboxPreviewAccess::*;
        let cases = [
            (Public, None, PreviewGateAccess::Public),
            (Public, Some(HASH), PreviewGateAccess::Public),
            (
                Password,
                Some(HASH),
                PreviewGateAccess::Password {
                    password_hash: HASH.to_string(),
                },
            ),
            (Password, None, PreviewGateAccess::PasswordMissing),
            (TempsLogin, None, PreviewGateAccess::TempsLogin),
            (TempsLogin, Some(HASH), PreviewGateAccess::TempsLogin),
        ];
        for (access, hash, expected) in cases {
            let gate = PreviewGate::from_row(gate_row(access, hash, &[]));
            assert_eq!(gate.access, expected, "{access:?} {hash:?}");
            assert_eq!(gate.sandbox_id, 42);
        }

        let gate = PreviewGate::from_row(gate_row(
            Public,
            None,
            &["10.0.0.0/8", "203.0.113.7/32", "2001:db8::/32"],
        ));
        assert!(gate.admits_ip(Some(ip("10.1.2.3"))));
        assert!(gate.admits_ip(Some(ip("203.0.113.7"))));
        assert!(gate.admits_ip(Some(ip("::ffff:10.9.9.9"))), "mapped IPv4");
        assert!(gate.admits_ip(Some(ip("2001:db8::1"))));
        assert!(!gate.admits_ip(Some(ip("203.0.113.8"))));
        assert!(!gate.admits_ip(Some(ip("2001:db9::1"))));
        assert!(!gate.admits_ip(None), "an unknown address is refused");

        let open = PreviewGate::from_row(gate_row(Public, None, &[]));
        assert!(open.admits_ip(None), "no allow-list admits everyone");

        // An unreadable stored entry never opens the list.
        let unreadable = PreviewGate::from_row(gate_row(Public, None, &["not-a-cidr"]));
        assert!(!unreadable.admits_ip(Some(ip("10.1.2.3"))));
        let mixed = PreviewGate::from_row(gate_row(Public, None, &["not-a-cidr", "10.0.0.0/8"]));
        assert!(mixed.admits_ip(Some(ip("10.1.2.3"))));
        assert!(!mixed.admits_ip(Some(ip("192.0.2.1"))));
    }

    /// The decision table, end to end through `check_preview_auth`.
    #[tokio::test]
    async fn the_preview_decision_table() {
        use SandboxPreviewAccess::*;
        let none = Revocations::default();
        let inside = Some(ip("10.1.2.3"));
        let outside = Some(ip("192.0.2.1"));
        let session = login_cookie(42, HOST, 9, T0 + 600);

        // Public: anyone, unless the allow-list says otherwise.
        assert!(matches!(
            decide(gate_row(Public, None, &[]), outside, None, &none).await,
            PreviewAuthOutcome::Allow { .. }
        ));
        assert!(matches!(
            decide(gate_row(Public, None, &["10.0.0.0/8"]), inside, None, &none).await,
            PreviewAuthOutcome::Allow { .. }
        ));
        for client_ip in [outside, None] {
            let outcome = decide(
                gate_row(Public, None, &["10.0.0.0/8"]),
                client_ip,
                None,
                &none,
            )
            .await;
            assert!(
                matches!(&outcome, PreviewAuthOutcome::IpDenied { client_ip: seen, .. } if *seen == client_ip),
                "{outcome:?}"
            );
        }

        // The allow-list comes first in every mode, even with valid
        // credentials.
        for row in [
            gate_row(Password, Some(HASH), &["10.0.0.0/8"]),
            gate_row(Password, None, &["10.0.0.0/8"]),
            gate_row(TempsLogin, None, &["10.0.0.0/8"]),
        ] {
            let outcome = decide(row, outside, Some(&session), &none).await;
            assert!(
                matches!(outcome, PreviewAuthOutcome::IpDenied { .. }),
                "{outcome:?}"
            );
        }

        // Password: no cookie → the form; no hash → never served.
        assert!(matches!(
            decide(gate_row(Password, Some(HASH), &[]), outside, None, &none).await,
            PreviewAuthOutcome::LoginRequired { .. }
        ));
        assert!(matches!(
            decide(
                gate_row(Password, None, &[]),
                outside,
                Some(&session),
                &none
            )
            .await,
            PreviewAuthOutcome::PasswordMissing { .. }
        ));
        // A Temps login session does not open a password sandbox.
        assert!(matches!(
            decide(
                gate_row(Password, Some(HASH), &[]),
                outside,
                Some(&session),
                &none
            )
            .await,
            PreviewAuthOutcome::LoginRequired { .. }
        ));

        // Temps login: a session grant for this sandbox and host.
        assert!(matches!(
            decide(
                gate_row(TempsLogin, None, &[]),
                outside,
                Some(&session),
                &none
            )
            .await,
            PreviewAuthOutcome::Allow { .. }
        ));
        assert!(matches!(
            decide(
                gate_row(TempsLogin, None, &["10.0.0.0/8"]),
                inside,
                Some(&session),
                &none
            )
            .await,
            PreviewAuthOutcome::Allow { .. }
        ));
        let refused = [
            ("no cookie", None),
            ("another sandbox", Some(login_cookie(43, HOST, 9, T0 + 600))),
            (
                "another port",
                Some(login_cookie(
                    42,
                    "ws-aabbccdd11223344-3001.preview.example.test",
                    9,
                    T0 + 600,
                )),
            ),
            ("expired", Some(login_cookie(42, HOST, 9, T0))),
            ("garbage", Some("temps_preview_login=tg1.nope".to_string())),
        ];
        for (case, cookie) in refused {
            let outcome = decide(
                gate_row(TempsLogin, None, &[]),
                outside,
                cookie.as_deref(),
                &none,
            )
            .await;
            assert!(
                matches!(
                    outcome,
                    PreviewAuthOutcome::TempsLoginRequired { sandbox_id: 42, .. }
                ),
                "{case}: {outcome:?}"
            );
        }
        // A revoked grant is refused.
        let revoked = Revocations::new([9]);
        assert!(matches!(
            decide(
                gate_row(TempsLogin, None, &[]),
                outside,
                Some(&session),
                &revoked
            )
            .await,
            PreviewAuthOutcome::TempsLoginRequired { .. }
        ));
        // A password cookie does not open a Temps-login sandbox.
        let crypto = test_crypto();
        let password_cookie =
            encode_preview_cookie_subject(&crypto, "sbx_aabbccdd11223344", HASH, SystemTime::now())
                .expect("cookie");
        let header = format!("temps_preview_sbx_{HEX}={password_cookie}");
        assert!(matches!(
            decide(
                gate_row(TempsLogin, Some(HASH), &[]),
                outside,
                Some(&header),
                &none
            )
            .await,
            PreviewAuthOutcome::TempsLoginRequired { .. }
        ));
        // ...but opens the same sandbox in password access.
        assert!(matches!(
            decide(
                gate_row(Password, Some(HASH), &[]),
                outside,
                Some(&header),
                &none
            )
            .await,
            PreviewAuthOutcome::Allow { .. }
        ));

        // A missing sandbox is not found.
        let empty = SandboxLookupCache::new(Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![Vec::<sandboxes::Model>::new()])
                .into_connection(),
        ));
        assert!(matches!(
            check_preview_auth(
                &empty,
                &test_crypto(),
                &PreviewAuthLimiter::new(),
                preview_host(),
                &request(outside, None, &none, T0),
            )
            .await,
            PreviewAuthOutcome::NotFound { .. }
        ));
    }

    #[tokio::test]
    async fn a_rate_limited_client_gets_429_on_a_password_sandbox_only() {
        let limiter = PreviewAuthLimiter::new();
        let client = ip("192.0.2.1");
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(client, HEX);
        }
        let none = Revocations::default();
        let password = seeded(gate_row(SandboxPreviewAccess::Password, Some(HASH), &[])).await;
        assert!(matches!(
            check_preview_auth(
                &password,
                &test_crypto(),
                &limiter,
                preview_host(),
                &request(Some(client), None, &none, T0),
            )
            .await,
            PreviewAuthOutcome::RateLimited { .. }
        ));
        let public = seeded(gate_row(SandboxPreviewAccess::Public, None, &[])).await;
        assert!(matches!(
            check_preview_auth(
                &public,
                &test_crypto(),
                &limiter,
                preview_host(),
                &request(Some(client), None, &none, T0),
            )
            .await,
            PreviewAuthOutcome::Allow { .. }
        ));
    }

    #[test]
    fn refusal_messages_name_the_sandbox_the_address_and_the_fix() {
        let denied = ip_denied_message(HEX, Some(ip("::ffff:192.0.2.1")));
        assert!(denied.contains("sbx_aabbccdd11223344"));
        assert!(denied.contains("192.0.2.1 is not on it"), "{denied}");
        assert!(denied.contains("PUT /v1/sandboxes/sbx_aabbccdd11223344/preview-access"));
        let unknown = ip_denied_message(HEX, None);
        assert!(unknown.contains("could not determine your address"));

        assert!(password_missing_message(HEX)
            .contains("/v1/sandboxes/sbx_aabbccdd11223344/preview-password"));
        assert!(temps_login_required_message(HEX).contains("Open it in a browser"));
        assert!(temps_login_unconfigured_message(HEX).contains("no external URL"));
    }

    #[test]
    fn only_page_loads_are_sent_to_the_console_login() {
        // Browsers that send Sec-Fetch-Mode: only navigations.
        assert!(is_page_navigation(
            "GET",
            Some("navigate"),
            Some("*/*"),
            false
        ));
        assert!(!is_page_navigation(
            "GET",
            Some("cors"),
            Some("text/html"),
            false
        ));
        assert!(!is_page_navigation("GET", Some("no-cors"), None, false));
        // Without it: a GET or HEAD that accepts HTML.
        assert!(is_page_navigation(
            "GET",
            None,
            Some("text/html,application/xhtml+xml;q=0.9,*/*;q=0.8"),
            false
        ));
        assert!(is_page_navigation("HEAD", None, Some("TEXT/HTML"), false));
        assert!(!is_page_navigation(
            "GET",
            None,
            Some("application/json"),
            false
        ));
        assert!(!is_page_navigation("GET", None, None, false));
        // Never a write or a websocket upgrade.
        assert!(!is_page_navigation(
            "POST",
            Some("navigate"),
            Some("text/html"),
            false
        ));
        assert!(!is_page_navigation(
            "GET",
            Some("navigate"),
            Some("text/html"),
            true
        ));
    }

    #[test]
    fn the_login_cookie_is_stripped_before_forwarding_and_others_kept() {
        assert_eq!(
            cookie_header_without("a=1; b=2", "temps_preview_login"),
            None
        );
        assert_eq!(
            cookie_header_without("a=1; temps_preview_login=x; b=2", "temps_preview_login")
                .as_deref(),
            Some("a=1; b=2")
        );
        assert_eq!(
            cookie_header_without(
                "temps_preview_login=x;temps_preview_login=y",
                "temps_preview_login"
            )
            .as_deref(),
            Some("")
        );
        // A cookie whose name merely starts the same is someone else's.
        assert_eq!(
            cookie_header_without("temps_preview_login_x=1", "temps_preview_login"),
            None
        );
    }

    #[test]
    fn every_preview_credential_is_stripped_before_forwarding() {
        // Nothing to strip: nothing rewritten.
        assert_eq!(
            cookie_header_without_preview_credentials("a=1; session=abc"),
            None
        );
        // The login grant, this sandbox's password cookie and another
        // sandbox's (sent here on plain HTTP, where it is domain-wide) all
        // go; the application's own cookies stay, in order.
        assert_eq!(
            cookie_header_without_preview_credentials(
                "a=1; temps_preview_login=x; temps_preview_sbx_aaaaaaaaaaaaaaaa=p1; \
                 session=abc; temps_preview_sbx_bbbbbbbbbbbbbbbb=p2"
            )
            .as_deref(),
            Some("a=1; session=abc")
        );
        assert_eq!(
            cookie_header_without_preview_credentials("temps_preview_sbx_aaaaaaaaaaaaaaaa=p1")
                .as_deref(),
            Some("")
        );
        // A cookie that only resembles one is the application's.
        assert_eq!(
            cookie_header_without_preview_credentials("temps_preview_login_x=1; temps_preview=2"),
            None
        );
    }

    // ── Public access: the ports and paths that need no credential ───────

    /// A `password` sandbox whose owner made `rules` public.
    fn public_gate_row(rules: Vec<temps_workload::PublicPortRule>) -> sandboxes::Model {
        public_gate_row_with_status("running", rules)
    }

    fn public_gate_row_with_status(
        status: &str,
        rules: Vec<temps_workload::PublicPortRule>,
    ) -> sandboxes::Model {
        sandboxes::Model {
            public_access: sandboxes::StoredPublicAccess(
                temps_workload::SandboxPublicAccess { rules }
                    .normalized(&[])
                    .expect("valid public access"),
            ),
            status: status.to_string(),
            ..gate_row(SandboxPreviewAccess::Password, Some(HASH), &[])
        }
    }

    /// The outcome for `path` on a `password` sandbox with `rules`, from a
    /// client that carries no cookie at all — the whole point of the
    /// feature.
    async fn public_outcome(row: sandboxes::Model, path: &str) -> PreviewAuthOutcome {
        let cache = seeded(row).await;
        let none = Revocations::default();
        check_preview_auth(
            &cache,
            &test_crypto(),
            &PreviewAuthLimiter::new(),
            preview_host(),
            &request_for(path, Some(IpAddr::from([203, 0, 113, 9])), None, &none, T0),
        )
        .await
    }

    #[tokio::test]
    async fn with_no_rule_every_path_still_meets_the_password_wall() {
        for path in ["/", "/api/hook", "/api/events/1"] {
            let outcome = public_outcome(public_gate_row(Vec::new()), path).await;
            assert!(
                matches!(outcome, PreviewAuthOutcome::LoginRequired { .. }),
                "{path}: {outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_public_path_is_served_without_a_cookie_and_every_other_path_is_not() {
        let rules = || {
            vec![temps_workload::PublicPortRule::paths(
                3000,
                &["/api/hook", "/api/events/*"],
            )]
        };
        for path in [
            "/api/hook",
            "/api/hook/",
            "/api/events",
            "/api/events/42",
            "/api/events/deep/nested",
            // Normalised before matching, so these land on a public path.
            "/api//hook",
            "/api/./hook",
            "/other/../api/hook",
            "/%61pi/hook",
        ] {
            let outcome = public_outcome(public_gate_row(rules()), path).await;
            assert!(
                matches!(outcome, PreviewAuthOutcome::Allow { .. }),
                "{path} should be public: {outcome:?}"
            );
        }
        for path in [
            "/",
            "/index.html",
            "/api",
            "/api/hooks",
            "/api/hook-evil",
            // A prefix never matches a longer sibling name.
            "/api/events-evil",
            "/api/events-evil/sub",
            // Escaping a public path lands where it actually points.
            "/api/hook/../admin",
            "/api/events/../../admin",
            "/api/events/..%2f..%2fadmin",
            "/api/hook/..%2Fadmin",
            // An undecodable path is never public.
            "/api/hook%zz",
            "/api/hook%",
        ] {
            let outcome = public_outcome(public_gate_row(rules()), path).await;
            assert!(
                matches!(outcome, PreviewAuthOutcome::LoginRequired { .. }),
                "{path} must still meet the wall: {outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_whole_port_rule_opens_only_that_port() {
        // HOST is port 3000. A rule for 3000 opens every path on it.
        let on_this_port = vec![temps_workload::PublicPortRule::whole_port(3000)];
        for path in ["/", "/index.html", "/api/hook", "/anything/at/all"] {
            let outcome = public_outcome(public_gate_row(on_this_port.clone()), path).await;
            assert!(
                matches!(outcome, PreviewAuthOutcome::Allow { .. }),
                "{path}: {outcome:?}"
            );
        }
        // A rule for another port leaves this one gated, whatever the path.
        let other_port = vec![temps_workload::PublicPortRule::whole_port(8080)];
        for path in ["/", "/api/hook"] {
            let outcome = public_outcome(public_gate_row(other_port.clone()), path).await;
            assert!(
                matches!(outcome, PreviewAuthOutcome::LoginRequired { .. }),
                "{path}: {outcome:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_ip_allow_list_is_checked_before_any_public_rule() {
        // The allow-list admits 198.51.100.0/24; the request comes from
        // 203.0.113.9. A public rule says "no credential needed", not
        // "reachable from anywhere".
        let row = sandboxes::Model {
            preview_allowed_cidrs: vec!["198.51.100.0/24".to_string()],
            ..public_gate_row(vec![temps_workload::PublicPortRule::whole_port(3000)])
        };
        let outcome = public_outcome(row, "/api/hook").await;
        assert!(
            matches!(outcome, PreviewAuthOutcome::IpDenied { .. }),
            "{outcome:?}"
        );

        // From inside the allow-list the same request is served.
        let row = sandboxes::Model {
            preview_allowed_cidrs: vec!["203.0.113.0/24".to_string()],
            ..public_gate_row(vec![temps_workload::PublicPortRule::whole_port(3000)])
        };
        let outcome = public_outcome(row, "/api/hook").await;
        assert!(
            matches!(outcome, PreviewAuthOutcome::Allow { .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_public_path_of_a_sandbox_that_is_not_running_is_retryable_never_a_success() {
        for status in ["stopped", "paused", "starting", "hibernating", "failed"] {
            let row = public_gate_row_with_status(
                status,
                vec![temps_workload::PublicPortRule::paths(3000, &["/api/hook"])],
            );
            let outcome = public_outcome(row, "/api/hook").await;
            match outcome {
                PreviewAuthOutcome::NotRunning {
                    status: reported, ..
                } => assert_eq!(reported, status),
                other => panic!("{status} should not be served: {other:?}"),
            }
        }
        // A gated path on the same sandbox is unaffected: it meets the wall
        // exactly as it did before public access existed.
        let row = public_gate_row_with_status(
            "stopped",
            vec![temps_workload::PublicPortRule::paths(3000, &["/api/hook"])],
        );
        let outcome = public_outcome(row, "/").await;
        assert!(
            matches!(outcome, PreviewAuthOutcome::LoginRequired { .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_public_rule_also_admits_a_temps_login_sandbox_without_a_grant() {
        // The exception is about the caller holding no credential, not
        // about which gate the sandbox uses.
        let row = sandboxes::Model {
            public_access: sandboxes::StoredPublicAccess(
                temps_workload::SandboxPublicAccess {
                    rules: vec![temps_workload::PublicPortRule::paths(3000, &["/api/hook"])],
                }
                .normalized(&[])
                .expect("valid"),
            ),
            ..gate_row(SandboxPreviewAccess::TempsLogin, None, &[])
        };
        assert!(matches!(
            public_outcome(row, "/api/hook").await,
            PreviewAuthOutcome::Allow { .. }
        ));

        // And a sandbox in `password` access with no hash stored — which
        // serves nobody — still serves nobody on a gated path, but its
        // public path is served: the owner named it explicitly.
        let row = sandboxes::Model {
            public_access: sandboxes::StoredPublicAccess(
                temps_workload::SandboxPublicAccess {
                    rules: vec![temps_workload::PublicPortRule::paths(3000, &["/api/hook"])],
                }
                .normalized(&[])
                .expect("valid"),
            ),
            ..gate_row(SandboxPreviewAccess::Password, None, &[])
        };
        assert!(matches!(
            public_outcome(row.clone(), "/api/hook").await,
            PreviewAuthOutcome::Allow { .. }
        ));
        assert!(matches!(
            public_outcome(row, "/").await,
            PreviewAuthOutcome::PasswordMissing { .. }
        ));
    }

    #[tokio::test]
    async fn a_public_path_never_counts_against_the_password_rate_limiter() {
        // A busy public endpoint must not be able to lock its own sandbox's
        // password form, and must not be refused by a limiter it never
        // touches.
        let cache = seeded(public_gate_row(vec![
            temps_workload::PublicPortRule::paths(3000, &["/api/hook"]),
        ]))
        .await;
        let limiter = PreviewAuthLimiter::new();
        let ip = IpAddr::from([203, 0, 113, 9]);
        for _ in 0..(MAX_FAILURES + 5) {
            limiter.record_failure(ip, HEX);
        }
        assert!(limiter.is_blocked(ip, HEX));
        let none = Revocations::default();
        let outcome = check_preview_auth(
            &cache,
            &test_crypto(),
            &limiter,
            preview_host(),
            &request_for("/api/hook", Some(ip), None, &none, T0),
        )
        .await;
        assert!(
            matches!(outcome, PreviewAuthOutcome::Allow { .. }),
            "a public path is not the password form: {outcome:?}"
        );
        // The wall itself is still rate limited.
        let outcome = check_preview_auth(
            &cache,
            &test_crypto(),
            &limiter,
            preview_host(),
            &request_for("/", Some(ip), None, &none, T0),
        )
        .await;
        assert!(
            matches!(outcome, PreviewAuthOutcome::RateLimited { .. }),
            "{outcome:?}"
        );
    }
}
