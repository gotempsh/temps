// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use parking_lot::RwLock;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use temps_core::outbound::OutboundCall;
use temps_core::{DockerHandle, DockerUnavailable};
use tracing::{debug, error, info, warn};

use crate::types::{
    NetworkInterface, PlatformFeatures, PlatformInfo, PlatformVersion, PrivateIpInfo, PublicIpInfo,
    ServerMode,
};

/// Who is asked for this server's public address, in this order.
const PUBLIC_IP_SERVICES: [&str; 3] = [
    "https://api.ipify.org?format=json",
    "https://ipinfo.io/json",
    "https://api.myip.com",
];

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// All ways `PlatformInfoService` can fail.
#[derive(Debug, thiserror::Error)]
pub enum PlatformInfoError {
    /// The caller asked for Docker-derived information (container platform,
    /// architecture) but this process has no local Docker daemon.
    ///
    /// The profile and reason are surfaced verbatim so operators who see this
    /// in a log or an HTTP response immediately know what is missing and how
    /// to fix it.
    #[error(
        "The container platform is unknown: this process has no local Docker daemon \
         (serve profile '{profile}'): {reason}. Worker nodes report their own \
         architecture; join one with `temps join`"
    )]
    DockerUnavailable { profile: String, reason: String },

    /// The Docker daemon returned an error when queried for host information.
    #[error("Failed to read Docker daemon info: {0}")]
    Docker(#[from] bollard::errors::Error),

    /// Network interface enumeration failed at the OS level.
    #[error("Failed to enumerate network interfaces: {0}")]
    NetworkInterfaces(#[from] std::io::Error),
}

impl From<DockerUnavailable> for PlatformInfoError {
    fn from(e: DockerUnavailable) -> Self {
        Self::DockerUnavailable {
            profile: e.profile.to_string(),
            reason: e.reason,
        }
    }
}

// ---------------------------------------------------------------------------
// Internal cache
// ---------------------------------------------------------------------------

/// Cached network information
#[derive(Debug, Clone)]
struct CachedNetworkInfo {
    pub public_ip: Option<String>,
    pub private_ip: Option<String>,
    /// When `public_ip` was last looked up. Each address keeps its own
    /// time: refreshing one never makes the other look fresh.
    pub public_updated: Option<Instant>,
    /// When `private_ip` was last looked up.
    pub private_updated: Option<Instant>,
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PlatformInfoService {
    /// The process-wide Docker handle.  Always present; may be
    /// [`DockerHandle::Disabled`] when no daemon is available.  Callers that
    /// genuinely need a client call `handle.require()` and get a typed
    /// [`DockerUnavailable`] rather than a panic.
    docker: Arc<DockerHandle>,
    network_cache: Arc<RwLock<Option<CachedNetworkInfo>>>,
    cache_duration: Duration,
    features: PlatformFeatures,
    version: PlatformVersion,
}

impl PlatformInfoService {
    /// Build the service with a known-available Docker client.
    ///
    /// Wraps the client into a [`DockerHandle::Available`] so the rest of the
    /// service can work uniformly through the handle.
    pub fn new(docker: Arc<bollard::Docker>) -> Self {
        Self::with_handle(Arc::new(DockerHandle::available(docker)))
    }

    /// Build the service from a pre-constructed handle.
    ///
    /// The handle may be [`DockerHandle::Available`] or
    /// [`DockerHandle::Disabled`]; both are valid — calls to
    /// [`Self::get_platform_info`] on a disabled handle return a typed
    /// [`PlatformInfoError::DockerUnavailable`] instead of panicking.
    pub fn with_handle(handle: Arc<DockerHandle>) -> Self {
        let docker_present = handle.is_available();
        Self {
            docker: handle,
            network_cache: Arc::new(RwLock::new(None)),
            cache_duration: Duration::from_secs(600), // Cache for 10 minutes
            features: crate::types::PlatformFeatures::full(docker_present),
            version: PlatformVersion::from_build(""),
        }
    }

    /// Build the service for a process that deliberately has no Docker daemon.
    ///
    /// Network diagnostics, access-mode detection and the capabilities
    /// endpoint all keep working; only the daemon-derived container platform
    /// is unavailable, and it reports that as a typed error rather than
    /// guessing.
    pub fn without_docker() -> Self {
        Self::with_handle(Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_FULL,
            "no Docker client was provided to PlatformInfoService",
        )))
    }

    /// Replace the reported capability set.
    ///
    /// Called once at startup by the serve bootstrap, which is the only code
    /// that knows both the profile and which optional subsystems are truly
    /// registered.  Use [`PlatformFeatures::full`] or
    /// [`PlatformFeatures::control_plane`] to build the argument.
    pub fn with_features(mut self, features: PlatformFeatures) -> Self {
        self.features = features;
        self
    }

    /// Report `version` as the version this server runs. Called once at
    /// startup with the build the host registered; without it the service
    /// reports this crate's version.
    pub fn with_version(mut self, version: PlatformVersion) -> Self {
        self.version = version;
        self
    }

    /// The version this server runs, as served by `GET /platform/version`.
    /// A compile-time value: no Docker, database or network call.
    pub fn version(&self) -> &PlatformVersion {
        &self.version
    }

    /// Capabilities of this process, as served by `GET /platform/features`.
    pub fn features(&self) -> &PlatformFeatures {
        &self.features
    }

    /// OS type and supported platforms from the local Docker daemon.
    ///
    /// Returns [`PlatformInfoError::DockerUnavailable`] when this process has
    /// no daemon handle (e.g., `--profile control-plane`), or
    /// [`PlatformInfoError::Docker`] when the daemon is present but returns an
    /// error.
    pub async fn get_platform_info(&self) -> Result<PlatformInfo, PlatformInfoError> {
        info!("Getting platform info from Docker");

        let docker = self.docker.require()?;

        let info = docker.info().await?;

        // Get OS type and architecture from Docker info
        let os_type = info.os_type.unwrap_or_else(|| "unknown".to_string());
        let architecture = info.architecture.unwrap_or_else(|| "unknown".to_string());

        Ok(PlatformInfo::for_daemon(os_type, architecture))
    }

    pub async fn get_public_ip(&self) -> PublicIpInfo {
        // The address an administrator entered wins over the cache, which may
        // hold what a third party answered before.
        if let Some(address) = temps_core::outbound::public_address() {
            return PublicIpInfo {
                ip: Some(address.to_string()),
                source: Some("setting".to_string()),
                error: None,
            };
        }

        // Check cache first
        if let Some(cached) = self.get_cached_network_info() {
            if let Some(public_ip) = cached.public_ip {
                return PublicIpInfo {
                    ip: Some(public_ip),
                    source: Some("cache".to_string()),
                    error: None,
                };
            }
        }

        self.look_up_public_ip(&PUBLIC_IP_SERVICES).await
    }

    /// Ask `services` in turn for this server's public address.
    async fn look_up_public_ip(&self, services: &[&str]) -> PublicIpInfo {
        // Create HTTP client with timeout to prevent hanging
        let client = match temps_core::http_client::client_builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                error!("Failed to create HTTP client: {}", e);
                return PublicIpInfo {
                    ip: None,
                    source: None,
                    error: Some(format!("Failed to create HTTP client: {}", e)),
                };
            }
        };

        for service in services.iter().copied() {
            // Before every request: one can wait ten seconds, long enough for
            // an administrator to make the server private meanwhile.
            if let Err(blocked) = temps_core::outbound::permit(OutboundCall::PublicIpLookup) {
                return PublicIpInfo {
                    ip: None,
                    source: None,
                    error: Some(format!("{blocked}. Enter the public address there")),
                };
            }
            debug!(
                service,
                "Asking an external service for the public IP address"
            );
            match client.get(service).send().await {
                Ok(response) => {
                    if let Ok(json) = response.json::<serde_json::Value>().await {
                        // Extract IP from different response formats
                        let ip = if let Some(ip) = json.get("ip") {
                            ip.as_str().map(String::from)
                        } else if let Some(origin) = json.get("origin") {
                            origin.as_str().map(String::from)
                        } else {
                            None
                        };

                        if let Some(ip_address) = ip {
                            // Update cache with the new IP
                            self.update_cache_public_ip(Some(ip_address.clone()));

                            return PublicIpInfo {
                                ip: Some(ip_address),
                                source: Some(service.to_string()),
                                error: None,
                            };
                        }
                    }
                }
                Err(e) => {
                    debug!("Failed to get IP from {}: {}", service, e);
                    continue;
                }
            }
        }

        // If all services fail, return an error
        PublicIpInfo {
            ip: None,
            source: None,
            error: Some(
                "Unable to determine public IP address (all services timed out or unreachable)"
                    .to_string(),
            ),
        }
    }

    pub async fn get_private_ip(&self) -> Result<PrivateIpInfo, PlatformInfoError> {
        // Check cache first for primary IP
        if let Some(cached) = self.get_cached_network_info() {
            if cached.private_ip.is_some() {
                debug!("Using cached private IP");
                // Still need to return full PrivateIpInfo, so fetch interfaces
                // but use cached primary IP
            }
        }

        info!("Getting private IP address");

        // Get all network interfaces
        let interfaces = if_addrs::get_if_addrs()?;

        // Collect all non-loopback IPv4 and IPv6 addresses
        let mut ipv4_addresses = Vec::new();
        let mut ipv6_addresses = Vec::new();

        for interface in interfaces {
            // Skip loopback interfaces
            if interface.is_loopback() {
                continue;
            }

            match interface.ip() {
                IpAddr::V4(addr) => {
                    // Check if it's a private IP address (RFC 1918)
                    let octets = addr.octets();
                    let is_private = (octets[0] == 10) || // 10.0.0.0/8
                        (octets[0] == 172 && (16..=31).contains(&octets[1])) || // 172.16.0.0/12
                        (octets[0] == 192 && octets[1] == 168); // 192.168.0.0/16

                    ipv4_addresses.push(NetworkInterface {
                        address: addr.to_string(),
                        interface: interface.name,
                        is_private: Some(is_private),
                        is_link_local: None,
                        is_unique_local: None,
                    });
                }
                IpAddr::V6(addr) => {
                    // Check if it's a link-local or unique local address
                    let is_link_local = addr.segments()[0] == 0xfe80;
                    let is_unique_local = (addr.segments()[0] & 0xfe00) == 0xfc00;

                    ipv6_addresses.push(NetworkInterface {
                        address: addr.to_string(),
                        interface: interface.name,
                        is_private: None,
                        is_link_local: Some(is_link_local),
                        is_unique_local: Some(is_unique_local),
                    });
                }
            }
        }

        // Find the most likely private IP (prefer 192.168.x.x, then 10.x.x.x, then 172.16-31.x.x)
        let primary_private_ip = ipv4_addresses
            .iter()
            .filter(|iface| iface.is_private.unwrap_or(false))
            .min_by_key(|iface| {
                let ip = &iface.address;
                if ip.starts_with("192.168.") {
                    0
                } else if ip.starts_with("10.") {
                    1
                } else {
                    2
                }
            })
            .map(|iface| iface.address.clone());

        // Cache the primary IP
        if let Some(ref primary_ip) = primary_private_ip {
            self.update_cache_private_ip(Some(primary_ip.clone()));
        }

        Ok(PrivateIpInfo {
            primary_ip: primary_private_ip,
            ipv4_addresses,
            ipv6_addresses,
        })
    }

    /// Get the server mode from request headers
    pub async fn get_server_mode_from_headers(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> ServerMode {
        // Check for Cloudflare headers first
        let has_cf_ray = headers.get("cf-ray").is_some();
        let has_cf_connecting_ip = headers.get("cf-connecting-ip").is_some();

        if has_cf_ray || has_cf_connecting_ip {
            return ServerMode::CloudflareTunnel;
        }

        // Get the Host header to check what address was used to access the API
        let host_header = headers
            .get("host")
            .and_then(|h| h.to_str().ok())
            .map(|h| h.to_string());

        // Check if accessing via localhost or local IP
        let is_local_access = host_header
            .as_ref()
            .map(|host| {
                let host_without_port = host.split(':').next().unwrap_or(host);

                host_without_port == "localhost"
                    || host_without_port == "127.0.0.1"
                    || host_without_port == "::1"
                    || is_private_ip(host_without_port)
            })
            .unwrap_or(false);

        if is_local_access {
            return ServerMode::Local;
        }

        // For non-local, non-Cloudflare access, determine if NAT or Direct
        let cached_info = self.get_cached_network_info();

        if let Some(info) = cached_info {
            // The entered address wins here too: a private server never has a
            // looked-up one, which would read as a server without any.
            let public_ip = temps_core::outbound::public_address()
                .map(|address| address.to_string())
                .or(info.public_ip);
            self.determine_mode_from_ips(&public_ip, &info.private_ip)
        } else {
            // Default to Direct if we can't determine
            ServerMode::Direct
        }
    }

    /// Cached network information with every address whose own lookup has
    /// expired left out; `None` when neither is still fresh.
    fn get_cached_network_info(&self) -> Option<CachedNetworkInfo> {
        let cache_read = self.network_cache.read();
        let cached = cache_read.as_ref()?;
        let fresh = |at: Option<Instant>| at.is_some_and(|at| at.elapsed() < self.cache_duration);
        let public_fresh = fresh(cached.public_updated);
        let private_fresh = fresh(cached.private_updated);
        if !public_fresh && !private_fresh {
            return None;
        }
        debug!("Using cached network info");
        Some(CachedNetworkInfo {
            public_ip: cached.public_ip.clone().filter(|_| public_fresh),
            private_ip: cached.private_ip.clone().filter(|_| private_fresh),
            public_updated: cached.public_updated.filter(|_| public_fresh),
            private_updated: cached.private_updated.filter(|_| private_fresh),
        })
    }

    /// Update cached public IP
    fn update_cache_public_ip(&self, public_ip: Option<String>) {
        let mut cache_write = self.network_cache.write();
        let cached = cache_write.get_or_insert_with(|| CachedNetworkInfo {
            public_ip: None,
            private_ip: None,
            public_updated: None,
            private_updated: None,
        });
        cached.public_ip = public_ip;
        cached.public_updated = Some(Instant::now());
    }

    /// Update cached private IP
    fn update_cache_private_ip(&self, private_ip: Option<String>) {
        let mut cache_write = self.network_cache.write();
        let cached = cache_write.get_or_insert_with(|| CachedNetworkInfo {
            public_ip: None,
            private_ip: None,
            public_updated: None,
            private_updated: None,
        });
        cached.private_ip = private_ip;
        cached.private_updated = Some(Instant::now());
    }

    /// Seed both cached addresses, so a test reads them without a lookup.
    #[cfg(test)]
    pub(crate) fn seed_network_cache(&self, public_ip: &str, private_ip: &str) {
        self.update_cache_public_ip(Some(public_ip.to_string()));
        self.update_cache_private_ip(Some(private_ip.to_string()));
    }

    /// Force refresh the cached information.
    ///
    /// Errors from the individual lookups are discarded — this is a
    /// best-effort warm-up; stale data in the cache is better than nothing.
    pub async fn refresh_network_cache(&self) -> Result<(), PlatformInfoError> {
        info!("Refreshing network cache");

        // Clear existing cache
        {
            let mut cache_write = self.network_cache.write();
            *cache_write = None;
        }

        // Fetch new info (errors are intentionally swallowed — this is a
        // best-effort warm-up; the cache will be populated on next request)
        let _ = self.get_public_ip().await;
        let _ = self.get_private_ip().await;

        Ok(())
    }

    /// Get just the cached public IP without fetching
    pub fn get_cached_public_ip(&self) -> Option<String> {
        self.get_cached_network_info()
            .and_then(|info| info.public_ip)
    }

    /// Get just the cached private IP without fetching
    pub fn get_cached_private_ip(&self) -> Option<String> {
        self.get_cached_network_info()
            .and_then(|info| info.private_ip)
    }

    /// Get public IP with automatic cache refresh if needed
    pub async fn get_public_ip_with_fallback(&self) -> Option<String> {
        // The entered address wins here too, or DNS records would keep the
        // one looked up before it was entered.
        if let Some(address) = temps_core::outbound::public_address() {
            return Some(address.to_string());
        }

        // Try cache first
        if let Some(ip) = self.get_cached_public_ip() {
            return Some(ip);
        }

        // Cache miss or expired - fetch fresh data
        debug!("Public IP not in cache, fetching...");
        let ip_info = self.get_public_ip().await;
        ip_info.ip
    }

    /// Get private IP with automatic cache refresh if needed
    pub async fn get_private_ip_with_fallback(&self) -> Option<String> {
        // Try cache first
        if let Some(ip) = self.get_cached_private_ip() {
            return Some(ip);
        }

        // Cache miss or expired - fetch fresh data
        debug!("Private IP not in cache, fetching...");
        match self.get_private_ip().await {
            Ok(ip_info) => ip_info.primary_ip,
            Err(e) => {
                error!("Failed to get private IP: {}", e);
                None
            }
        }
    }

    /// Determine server mode from IP addresses
    fn determine_mode_from_ips(
        &self,
        public_ip: &Option<String>,
        private_ip: &Option<String>,
    ) -> ServerMode {
        match (public_ip, private_ip) {
            (Some(pub_ip), Some(priv_ip)) if pub_ip != priv_ip && is_private_ip(priv_ip) => {
                ServerMode::Nat
            }
            (Some(_), _) => ServerMode::Direct,
            _ => ServerMode::Local, // No public IP means local only
        }
    }
}

/// Check if an IP address is in a private range (RFC1918)
fn is_private_ip(ip: &str) -> bool {
    if let Ok(addr) = ip.parse::<std::net::IpAddr>() {
        match addr {
            std::net::IpAddr::V4(ipv4) => {
                ipv4.is_private() || ipv4.is_loopback() || ipv4.is_link_local()
            }
            std::net::IpAddr::V6(ipv6) => {
                ipv6.is_loopback() ||
                ipv6.is_unspecified() ||
                // Check for link-local (fe80::/10)
                (ipv6.segments()[0] & 0xffc0) == 0xfe80 ||
                // Check for unique local (fc00::/7)
                (ipv6.segments()[0] & 0xfe00) == 0xfc00
            }
        }
    } else {
        false
    }
}

/// The control plane's public address for whoever must not guess it from
/// DNS (*Make it reachable*): the address the public-IP lookup found,
/// cached like every other read of it.
#[async_trait::async_trait]
impl temps_core::server_public_address::ServerPublicAddress for PlatformInfoService {
    async fn detected_public_ip(&self) -> Option<IpAddr> {
        self.get_public_ip_with_fallback()
            .await
            .and_then(|ip| ip.trim().parse::<IpAddr>().ok())
    }

    fn own_addresses(&self) -> Vec<IpAddr> {
        match if_addrs::get_if_addrs() {
            Ok(interfaces) => interfaces
                .into_iter()
                .filter(|interface| is_network_interface(&interface.name))
                .map(|interface| interface.ip())
                .collect(),
            Err(error) => {
                warn!(%error, "could not list this machine's network interfaces");
                Vec::new()
            }
        }
    }
}

/// Whether an address on this interface is one other machines can reach this
/// one at. Container and VM bridges exist inside this machine only.
fn is_network_interface(name: &str) -> bool {
    !temps_core::private_network::is_container_interface(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bridges and pairs a container engine makes are inside this machine:
    /// an address on one is not an address of this server on a network.
    #[test]
    fn container_networks_are_not_this_servers_addresses() {
        for name in [
            "docker0",
            "br-1f2e3d4c5b6a",
            "veth12ab34c",
            "cni0",
            "podman1",
            "virbr0",
            "vmnet8",
            "bridge100",
        ] {
            assert!(!is_network_interface(name), "{name}");
        }
        for name in ["eth0", "enp3s0", "en0", "wg0", "tailscale0", "br0", "lo"] {
            assert!(is_network_interface(name), "{name}");
        }
    }

    // ------------------------------------------------------------------
    // PlatformInfoError
    // ------------------------------------------------------------------

    #[test]
    fn docker_unavailable_error_names_profile_and_remedy() {
        let err = PlatformInfoError::DockerUnavailable {
            profile: temps_core::PROFILE_CONTROL_PLANE.to_string(),
            reason: "started with --profile control-plane".to_string(),
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("control-plane"),
            "message must include profile: {rendered}"
        );
        assert!(
            rendered.contains("temps join"),
            "message must include the remedy: {rendered}"
        );
    }

    #[test]
    fn docker_unavailable_converts_from_core_type() {
        use temps_core::CONTROL_PLANE_DOCKER_REASON;
        let handle = DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            CONTROL_PLANE_DOCKER_REASON,
        );
        let core_err = handle.require().expect_err("disabled handle must error");
        let infra_err = PlatformInfoError::from(core_err);

        let rendered = infra_err.to_string();
        assert!(rendered.contains("control-plane"), "{rendered}");
    }

    // ------------------------------------------------------------------
    // Service construction and features
    // ------------------------------------------------------------------

    #[test]
    fn with_handle_disabled_reports_docker_false_in_default_features() {
        let handle = Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_FULL,
            "unit test",
        ));
        let service = PlatformInfoService::with_handle(handle);
        assert!(!service.features().docker);
    }

    #[test]
    fn without_docker_convenience_constructor_matches_with_handle_disabled() {
        let service = PlatformInfoService::without_docker();
        assert!(!service.features().docker);
        assert_eq!(service.features().profile, temps_core::PROFILE_FULL);
    }

    #[test]
    fn default_features_describe_the_full_profile() {
        let service = PlatformInfoService::without_docker();
        let features = service.features();

        assert_eq!(features.profile, temps_core::PROFILE_FULL);
        assert!(features.deployments_local);
        assert!(features.managed_services);
        assert!(features.backups_local);
        assert!(features.sandboxes);
        // No daemon was supplied, so docker must be false.
        assert!(!features.docker);
    }

    #[test]
    fn features_are_replaced_wholesale_by_the_bootstrap() {
        let service = PlatformInfoService::without_docker()
            .with_features(PlatformFeatures::control_plane(false, false, false, false));

        assert_eq!(
            service.features().profile,
            temps_core::PROFILE_CONTROL_PLANE
        );
        assert!(!service.features().deployments_local);
        assert!(!service.features().managed_services);
    }

    // ------------------------------------------------------------------
    // get_platform_info — typed error for missing daemon
    // ------------------------------------------------------------------

    #[test]
    fn platform_info_carries_the_server_version() {
        let info = PlatformInfo::for_daemon("Linux".into(), "x86_64".into());
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert!(!info.version.is_empty());
        assert_eq!(info.platforms, vec!["linux/x86_64".to_string()]);
    }

    #[tokio::test]
    async fn platform_info_without_a_daemon_returns_typed_error() {
        let handle = Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        ));
        let service = PlatformInfoService::with_handle(handle)
            .with_features(PlatformFeatures::control_plane(false, false, false, false));

        let err = service
            .get_platform_info()
            .await
            .expect_err("no daemon handle is available");

        match &err {
            PlatformInfoError::DockerUnavailable { profile, .. } => {
                assert_eq!(profile, temps_core::PROFILE_CONTROL_PLANE);
            }
            other => panic!("expected DockerUnavailable, got {other:?}"),
        }

        let rendered = err.to_string();
        assert!(rendered.contains("control-plane"), "{rendered}");
        assert!(rendered.contains("temps join"), "{rendered}");
    }

    // ------------------------------------------------------------------
    // Network cache
    // ------------------------------------------------------------------

    /// Refreshing the private address must not make an expired public one
    /// look fresh: *Make it reachable* points DNS at the public address.
    #[test]
    fn a_private_ip_refresh_never_revives_an_expired_public_ip() {
        let service = PlatformInfoService::without_docker();
        service.update_cache_public_ip(Some("203.0.113.5".into()));
        assert_eq!(
            service.get_cached_public_ip().as_deref(),
            Some("203.0.113.5")
        );

        // The public lookup expires.
        let expired = Instant::now()
            .checked_sub(service.cache_duration + Duration::from_secs(1))
            .expect("the monotonic clock is past one cache period");
        if let Some(cached) = service.network_cache.write().as_mut() {
            cached.public_updated = Some(expired);
        }
        assert_eq!(service.get_cached_public_ip(), None);

        // A private-address refresh afterwards keeps it expired.
        service.update_cache_private_ip(Some("10.0.0.5".into()));
        assert_eq!(service.get_cached_public_ip(), None);
        assert_eq!(service.get_cached_private_ip().as_deref(), Some("10.0.0.5"));

        // A fresh public lookup is served again.
        service.update_cache_public_ip(Some("203.0.113.6".into()));
        assert_eq!(
            service.get_cached_public_ip().as_deref(),
            Some("203.0.113.6")
        );
    }

    #[tokio::test]
    async fn a_private_server_asks_nobody_for_its_public_address() {
        let service = PlatformInfoService::with_handle(Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        )));
        let _private = temps_core::outbound::testing::private_server(true);
        let unknown = service.get_public_ip().await;
        assert_eq!(unknown.ip, None);
        let error = unknown.error.expect("says why");
        assert!(error.contains("Outgoing connections"), "{error}");

        // The entered address answers, over one a third party gave before.
        service.update_cache_public_ip(Some("198.51.100.1".to_string()));
        let _address =
            temps_core::outbound::testing::public_address("203.0.113.7".parse().unwrap());
        let entered = service.get_public_ip().await;
        assert_eq!(entered.ip.as_deref(), Some("203.0.113.7"));
        assert_eq!(entered.source.as_deref(), Some("setting"));
        // Also for what creates DNS records.
        assert_eq!(
            service.get_public_ip_with_fallback().await.as_deref(),
            Some("203.0.113.7")
        );
    }

    #[tokio::test]
    async fn the_entered_address_decides_the_access_mode() {
        let service = PlatformInfoService::with_handle(Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        )));
        let _private = temps_core::outbound::testing::private_server(true);
        // Only the private address was read, as after a restart.
        service.update_cache_private_ip(Some("10.0.0.5".to_string()));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", "console.example.com".parse().unwrap());
        assert_eq!(
            service.get_server_mode_from_headers(&headers).await,
            ServerMode::Local
        );
        let _address =
            temps_core::outbound::testing::public_address("203.0.113.7".parse().unwrap());
        assert_eq!(
            service.get_server_mode_from_headers(&headers).await,
            ServerMode::Nat
        );
    }

    /// The setting applies to a lookup that is already running: the next
    /// service is not asked.
    #[tokio::test]
    async fn a_lookup_stops_when_the_server_becomes_private_meanwhile() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let service = PlatformInfoService::with_handle(Arc::new(DockerHandle::disabled(
            temps_core::PROFILE_CONTROL_PLANE,
            temps_core::CONTROL_PLANE_DOCKER_REASON,
        )));
        let _open = temps_core::outbound::testing::private_server(false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]).await;
                // On this test's thread, for the rest of it.
                std::mem::forget(temps_core::outbound::testing::private_server(true));
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 503 Busy\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let answer = service.look_up_public_ip(&[&url, &url]).await;
        assert_eq!(answer.ip, None);
        let error = answer.error.expect("says why");
        assert!(error.contains("Outgoing connections"), "{error}");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
