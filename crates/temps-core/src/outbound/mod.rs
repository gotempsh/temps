// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The addresses Temps itself contacts, and the switch that stops the calls
//! it makes on its own.
//!
//! [`declared`] is the full list, read from `addresses.json`: what each
//! address is for, when it is contacted and what stops it. The API, the
//! console and the CLI all show that list, and
//! `scripts/outbound_addresses.py` fails CI when the source names a host the
//! list does not, so the list cannot fall behind the code.
//!
//! An [`OutboundCall`] is one no connected service needs, most of them made
//! without anybody asking. Every place that makes one calls [`permit`]
//! immediately before the request; while the "private server" setting is on,
//! `permit` answers with [`OutboundBlocked`] and nothing leaves the machine.
//! Calls to services an operator connected (a Git provider, a DNS provider, a certificate
//! authority) are listed but not stopped: the operator asked for those, and
//! removing the connection is what ends them.

use arc_swap::ArcSwapOption;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use utoipa::ToSchema;

#[cfg(test)]
mod tests;

/// A call the private server setting stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutboundCall {
    /// Look for a newer Temps release.
    UpdateCheck,
    /// Ask a third party which public address this server has.
    PublicIpLookup,
    /// Send anonymous usage events.
    AnonymousTelemetry,
    /// Send a failed deployment's report to the Temps maintainers.
    FailureReport,
    /// Download the IP geolocation databases.
    GeoDatabase,
    /// Refresh the list of Cloudflare's addresses.
    CloudflareRanges,
    /// Refresh the list of Bunny's addresses.
    BunnyRanges,
    /// Download the lists of known-hostile addresses.
    ShieldFeeds,
    /// Refresh AI model names and prices.
    ModelCatalog,
    /// Look up the newest versions of the coding agents.
    CodingAgentVersions,
    /// List the plugins that can be installed.
    PluginCatalog,
    /// Download the browser that takes screenshots.
    ScreenshotBrowser,
    /// Fall back to public DNS resolvers when the host's do not answer.
    PublicDnsFallback,
}

impl OutboundCall {
    /// Every one of them, in the order the list shows them.
    pub const ALL: &'static [Self] = &[
        Self::UpdateCheck,
        Self::PublicIpLookup,
        Self::AnonymousTelemetry,
        Self::FailureReport,
        Self::GeoDatabase,
        Self::CloudflareRanges,
        Self::BunnyRanges,
        Self::ShieldFeeds,
        Self::ModelCatalog,
        Self::CodingAgentVersions,
        Self::PluginCatalog,
        Self::ScreenshotBrowser,
        Self::PublicDnsFallback,
    ];

    /// The name this call has in the list, the API and the logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UpdateCheck => "update_check",
            Self::PublicIpLookup => "public_ip_lookup",
            Self::AnonymousTelemetry => "anonymous_telemetry",
            Self::FailureReport => "failure_report",
            Self::GeoDatabase => "geo_database",
            Self::CloudflareRanges => "cloudflare_ranges",
            Self::BunnyRanges => "bunny_ranges",
            Self::ShieldFeeds => "shield_feeds",
            Self::ModelCatalog => "model_catalog",
            Self::CodingAgentVersions => "coding_agent_versions",
            Self::PluginCatalog => "plugin_catalog",
            Self::ScreenshotBrowser => "screenshot_browser",
            Self::PublicDnsFallback => "public_dns_fallback",
        }
    }
}

impl std::fmt::Display for OutboundCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The private server setting stopped a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "Temps did not make the '{call}' call: this server is set to private \
     (Settings > Outgoing connections)"
)]
pub struct OutboundBlocked {
    pub call: OutboundCall,
}

/// Mirrors `settings.private_server.enabled`. Published by the settings cache
/// whenever it loads or reloads the row, so call sites never read the database.
static PRIVATE_SERVER: AtomicBool = AtomicBool::new(false);

/// Record whether this server is private. Called by the settings cache.
pub fn set_private_server(enabled: bool) {
    PRIVATE_SERVER.store(enabled, Ordering::Relaxed);
}

/// Mirrors `settings.private_server.public_address`.
static PUBLIC_ADDRESS: ArcSwapOption<IpAddr> = ArcSwapOption::const_empty();

/// Record the address an administrator entered for this server.
pub fn set_public_address(address: Option<IpAddr>) {
    PUBLIC_ADDRESS.store(address.map(Arc::new));
}

/// The address an administrator entered for this server, which is used
/// instead of asking a third party for it.
pub fn public_address() -> Option<IpAddr> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(address) = testing::overridden_address() {
        return Some(address);
    }
    PUBLIC_ADDRESS.load().as_deref().copied()
}

/// Whether the private server setting is on.
pub fn is_private_server() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(enabled) = testing::overridden() {
        return enabled;
    }
    PRIVATE_SERVER.load(Ordering::Relaxed)
}

/// Lets a test make this server private without changing the process-wide
/// value other tests read at the same time.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use std::cell::Cell;
    use std::net::IpAddr;

    thread_local! {
        static OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
        static ADDRESS: Cell<Option<IpAddr>> = const { Cell::new(None) };
    }

    pub(super) fn overridden_address() -> Option<IpAddr> {
        ADDRESS.get()
    }

    /// Restores the previous address when dropped.
    #[must_use]
    pub struct PublicAddressForTest(Option<IpAddr>);

    impl Drop for PublicAddressForTest {
        fn drop(&mut self) {
            ADDRESS.set(self.0);
        }
    }

    /// Set the entered public address for this thread.
    pub fn public_address(address: IpAddr) -> PublicAddressForTest {
        PublicAddressForTest(ADDRESS.replace(Some(address)))
    }

    pub(super) fn overridden() -> Option<bool> {
        OVERRIDE.get()
    }

    /// Restores the previous value when dropped.
    #[must_use]
    pub struct PrivateServerForTest(Option<bool>);

    impl Drop for PrivateServerForTest {
        fn drop(&mut self) {
            OVERRIDE.set(self.0);
        }
    }

    /// Set the private server setting for this thread, which is the whole of
    /// a `#[tokio::test]` on the default runtime.
    pub fn private_server(enabled: bool) -> PrivateServerForTest {
        PrivateServerForTest(OVERRIDE.replace(Some(enabled)))
    }
}

/// Whether `call` may leave the machine now. A single relaxed load, so it can
/// stand on any path; call it immediately before the request rather than when
/// the task starts, so switching the setting applies to loops that already run.
pub fn permit(call: OutboundCall) -> Result<(), OutboundBlocked> {
    if is_private_server() {
        Err(OutboundBlocked { call })
    } else {
        Ok(())
    }
}

/// What makes Temps contact an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutboundTrigger {
    /// Temps does it on its own.
    Automatic,
    /// Something an operator connected or switched on needs it.
    Configured,
    /// Only while somebody runs a command or presses a button.
    OnRequest,
}

/// One declared destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OutboundDestination {
    /// Stable name. For a call the private server setting stops, the
    /// [`OutboundCall`]'s name.
    pub id: String,
    /// What Temps does there.
    pub title: String,
    pub trigger: OutboundTrigger,
    /// Hostnames (or addresses) contacted, as a firewall needs them. A leading
    /// `*.` stands for any one label.
    pub hosts: Vec<String>,
    /// Ports and protocol, e.g. `443/tcp`.
    pub ports: Vec<String>,
    /// Why, and what is lost without it.
    pub purpose: String,
    /// When it happens.
    pub when: String,
    /// What stops it.
    pub stopped_by: String,
    /// Whether the private server setting stops it.
    pub stopped_by_private_server: bool,
    /// Crates allowed to name these hosts. Checked by
    /// `scripts/outbound_addresses.py`; not part of the API.
    #[serde(default, skip_serializing)]
    #[schema(ignore)]
    pub crates: Vec<String>,
}

/// The parts of `addresses.json` the server uses. `references` (hosts that
/// only appear in links and identifiers) is for the CI check.
#[derive(Debug, Deserialize)]
struct AddressFile {
    destinations: Vec<OutboundDestination>,
}

const ADDRESSES: &str = include_str!("addresses.json");

/// Every address Temps contacts, in the order to show them.
///
/// The file is compiled in and covered by a test, so a parse failure means a
/// build that never passed CI; it is logged and reported as an empty list
/// rather than a panic.
pub fn declared() -> &'static [OutboundDestination] {
    static DECLARED: OnceLock<Vec<OutboundDestination>> = OnceLock::new();
    DECLARED.get_or_init(|| {
        serde_json::from_str::<AddressFile>(ADDRESSES)
            .map(|file| file.destinations)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "The compiled-in list of outgoing addresses does not parse");
                Vec::new()
            })
    })
}
