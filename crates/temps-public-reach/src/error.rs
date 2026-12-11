// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use temps_config::ConfigServiceError;

/// Why the instance could not run or record a public reachability
/// measurement. An observer that is down or rate limited is not an error:
/// it yields an `unmeasured` result.
#[derive(Debug, thiserror::Error)]
pub enum PublicReachError {
    #[error(
        "no reachability observer is configured; set its URL under Settings → Public \
         reachability (or with PUT /api/system/public-reach/observer) before measuring"
    )]
    NotConfigured,
    #[error(
        "this process does not run the proxy that serves ports 80 and 443 (split console and \
         proxy), so it cannot answer the observer; measure from a `temps serve` process that runs both"
    )]
    ProxyNotInProcess,
    #[error("a reachability measurement could not start: {source}")]
    Busy {
        #[source]
        source: temps_core::public_reach::ReachChallengeError,
    },
    /// `url` never carries credentials: it is built with
    /// `service::redacted_url`.
    #[error("invalid reachability observer URL '{url}': {reason}")]
    InvalidObserverUrl { url: String, reason: String },
    #[error("could not {operation} the instance settings: {source}")]
    Settings {
        operation: &'static str,
        #[source]
        source: ConfigServiceError,
    },
}
