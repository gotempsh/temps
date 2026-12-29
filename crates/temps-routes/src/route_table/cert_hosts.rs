// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The hostnames the proxy may get a certificate for on demand (ADR-018):
//! published apps, and the sandbox previews someone with access asked for.

use super::{CachedPeerTable, RouteTableSnapshot};
use std::sync::Arc;

impl RouteTableSnapshot {
    pub(super) fn cert_eligible_hosts(&self) -> Vec<String> {
        self.legacy
            .exact
            .iter()
            .filter(|(host, r)| r.cert_eligible && !host.starts_with("*."))
            .map(|(host, _)| host.clone())
            .chain(self.preview_cert_hosts.iter().cloned())
            .collect()
    }
}

impl CachedPeerTable {
    /// Return all currently-loaded hostnames that may get a certificate on
    /// demand.
    ///
    /// Used for an immediate one-time provisioning pass after the cert manager
    /// is wired up (covers domains already in the table from the initial load).
    pub fn cert_eligible_hosts(&self) -> Vec<String> {
        self.route_snapshot.load().cert_eligible_hosts()
    }

    /// Whether `host` (lower-cased) is the preview of a sandbox port someone
    /// with access asked for. Any other `ws-<id>-<port>` name is not, so a
    /// stranger naming ports cannot spend certificate orders.
    pub fn is_preview_cert_host(&self, host: &str) -> bool {
        self.route_snapshot.load().preview_cert_hosts.contains(host)
    }

    /// Ask for a certificate for the preview `host`, for cross-crate tests
    /// without database setup.
    #[doc(hidden)]
    pub fn insert_preview_cert_host_for_test(&self, host: &str) {
        let mut snapshot = (*self.route_snapshot.load_full()).clone();
        snapshot.preview_cert_hosts.insert(host.to_string());
        self.route_snapshot.store(Arc::new(snapshot));
    }
}
