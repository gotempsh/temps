// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The origin (scheme and port) Temps' proxy serves a hostname on.
//!
//! An environment's generated address (`<label>.<preview domain>`), a deployment
//! address and a custom domain are all served by the proxy's own listeners, so
//! whether they are reachable over HTTPS depends on what the proxy can serve for
//! that hostname, not on how the console is reached:
//!
//! - **External TLS** (`temps setup --tls-mode external`): a reverse proxy in
//!   front of Temps terminates TLS for every public hostname, and the external
//!   URL says on which scheme and port. Every hostname takes them.
//! - Otherwise **HTTPS on the TLS listener** when a stored certificate covers the
//!   hostname (the name itself or its wildcard parent), or on-demand TLS will
//!   issue one for it (its zone admits the name). The proxy redirects such a
//!   host to HTTPS too, so the address and the redirect never disagree.
//! - Otherwise **HTTP on the proxy's HTTP listener**.
//!
//! Before this rule every generated address copied the console URL's scheme
//! and port. A console behind its own TLS terminator (a tailnet name on `:8443`,
//! say) then gave every environment an address no listener serves.

use std::collections::HashSet;
use std::sync::Arc;

use crate::app_settings::zone_admits;

/// The hostnames a stored certificate covers, as the proxy serves TLS from them:
/// the `domains` rows with both a certificate and a private key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CertifiedHosts {
    exact: HashSet<String>,
    /// Parents of wildcard certificates: `example.com` for `*.example.com`.
    wildcard_parents: HashSet<String>,
}

impl CertifiedHosts {
    /// From the `domain` column of certified `domains` rows.
    pub fn from_names<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut hosts = Self::default();
        for name in names {
            let name = normalize(name.as_ref());
            match name.strip_prefix("*.") {
                Some(parent) if !parent.is_empty() => {
                    hosts.wildcard_parents.insert(parent.to_string());
                }
                Some(_) => {}
                None if !name.is_empty() => {
                    hosts.exact.insert(name);
                }
                None => {}
            }
        }
        hosts
    }

    /// Whether a certificate covers `host`: the name itself, or a wildcard
    /// for its parent (one label, as TLS wildcards match).
    pub fn covers(&self, host: &str) -> bool {
        let host = normalize(host);
        self.exact.contains(&host)
            || host
                .split_once('.')
                .is_some_and(|(_, parent)| self.wildcard_parents.contains(parent))
    }

    pub fn len(&self) -> usize {
        self.exact.len() + self.wildcard_parents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn normalize(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Everything needed to tell the origin of any hostname the proxy serves, read
/// once (settings, listeners, certificate coverage) and then asked per
/// hostname without further I/O. Build it with
/// [`crate::ConfigService::public_origins`].
#[derive(Debug, Clone)]
pub struct PublicOrigins {
    /// Scheme and port of the external URL when a reverse proxy terminates TLS.
    external: Option<(String, Option<u16>)>,
    http_port: u16,
    tls_port: Option<u16>,
    on_demand_zone: Option<String>,
    certified: Arc<CertifiedHosts>,
}

impl PublicOrigins {
    /// The origins of a proxy that terminates TLS itself, listening for HTTP
    /// on `http_port` and, when it has a TLS listener, on `tls_port`.
    pub fn served_by_proxy(
        http_port: u16,
        tls_port: Option<u16>,
        on_demand_zone: Option<String>,
        certified: Arc<CertifiedHosts>,
    ) -> Self {
        Self {
            external: None,
            http_port,
            tls_port,
            on_demand_zone,
            certified,
        }
    }

    /// The origins when a reverse proxy in front of Temps terminates TLS for
    /// every public hostname, on the scheme and port of `external_url`
    /// (`https` on its default port when it is unset or unreadable).
    pub fn behind_external_tls(external_url: Option<&str>) -> Self {
        let (scheme, port) = external_url
            .and_then(|url| url::Url::parse(url.trim()).ok())
            .map(|url| (url.scheme().to_string(), url.port()))
            .unwrap_or_else(|| ("https".to_string(), None));
        Self {
            external: Some((scheme, port)),
            http_port: 80,
            tls_port: None,
            on_demand_zone: None,
            certified: Arc::new(CertifiedHosts::default()),
        }
    }

    /// Whether `host` is served over HTTPS.
    pub fn serves_https(&self, host: &str) -> bool {
        if let Some((scheme, _)) = &self.external {
            return scheme == "https";
        }
        self.tls_port.is_some()
            && (self.certified.covers(host)
                || self
                    .on_demand_zone
                    .as_deref()
                    .is_some_and(|zone| zone_admits(zone, host)))
    }

    /// `host` as an absolute origin: `https://shop.example.com`,
    /// `http://shop-production.localho.st:8080`. A default port is left out.
    pub fn origin(&self, host: &str) -> String {
        let (scheme, port) = match &self.external {
            Some((scheme, port)) => (scheme.as_str(), *port),
            None if self.serves_https(host) => ("https", self.tls_port),
            None => ("http", Some(self.http_port)),
        };
        match port {
            Some(port) if !is_default_port(scheme, port) => format!("{scheme}://{host}:{port}"),
            _ => format!("{scheme}://{host}"),
        }
    }
}

fn is_default_port(scheme: &str, port: u16) -> bool {
    matches!((scheme, port), ("http", 80) | ("https", 443))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn certified(names: &[&str]) -> Arc<CertifiedHosts> {
        Arc::new(CertifiedHosts::from_names(names))
    }

    #[test]
    fn a_name_without_a_certificate_is_served_over_http_on_the_proxy_port() {
        // The reported setup: the console is reached over HTTPS on another
        // name and port, the preview domain has no certificate.
        let origins = PublicOrigins::served_by_proxy(80, Some(443), None, certified(&[]));
        assert_eq!(
            origins.origin("api-production.localho.st"),
            "http://api-production.localho.st"
        );
        let local = PublicOrigins::served_by_proxy(8080, Some(8443), None, certified(&[]));
        assert_eq!(
            local.origin("api-production.localho.st"),
            "http://api-production.localho.st:8080"
        );
    }

    #[test]
    fn a_wildcard_certificate_serves_its_direct_subdomains_over_https() {
        let origins =
            PublicOrigins::served_by_proxy(80, Some(443), None, certified(&["*.Apps.Example.com"]));
        assert_eq!(
            origins.origin("shop-production.apps.example.com"),
            "https://shop-production.apps.example.com"
        );
        // A wildcard covers one label only, as TLS matches it.
        assert_eq!(
            origins.origin("a.b.apps.example.com"),
            "http://a.b.apps.example.com"
        );
        assert_eq!(
            origins.origin("apps.example.com"),
            "http://apps.example.com"
        );
    }

    #[test]
    fn an_exact_certificate_serves_that_name_over_https_on_the_tls_port() {
        let origins = PublicOrigins::served_by_proxy(
            8080,
            Some(8443),
            None,
            certified(&["shop.example.com"]),
        );
        assert_eq!(
            origins.origin("shop.example.com."),
            "https://shop.example.com.:8443"
        );
        assert_eq!(
            origins.origin("other.example.com"),
            "http://other.example.com:8080"
        );
    }

    #[test]
    fn on_demand_tls_serves_the_names_its_zone_admits_over_https() {
        let origins = PublicOrigins::served_by_proxy(
            80,
            Some(443),
            Some("apps.example.com".to_string()),
            certified(&[]),
        );
        assert!(origins.serves_https("shop-production.apps.example.com"));
        assert!(!origins.serves_https("deep.shop.apps.example.com"));
        assert!(!origins.serves_https("shop.example.org"));
    }

    #[test]
    fn without_a_tls_listener_nothing_is_served_over_https() {
        let origins = PublicOrigins::served_by_proxy(
            80,
            None,
            Some("apps.example.com".to_string()),
            certified(&["*.apps.example.com"]),
        );
        assert_eq!(
            origins.origin("shop-production.apps.example.com"),
            "http://shop-production.apps.example.com"
        );
    }

    #[test]
    fn behind_external_tls_every_name_takes_the_external_scheme_and_port() {
        let origins = PublicOrigins::behind_external_tls(Some("https://manager.example.com"));
        assert_eq!(
            origins.origin("shop-production.apps.example.com"),
            "https://shop-production.apps.example.com"
        );
        let on_port = PublicOrigins::behind_external_tls(Some("https://manager.example.com:8443"));
        assert_eq!(
            on_port.origin("shop.example.com"),
            "https://shop.example.com:8443"
        );
        let unset = PublicOrigins::behind_external_tls(None);
        assert_eq!(unset.origin("shop.example.com"), "https://shop.example.com");
    }

    #[test]
    fn certified_hosts_ignore_empty_and_malformed_names() {
        let hosts = CertifiedHosts::from_names(["", "*.", " Shop.Example.com. "]);
        assert_eq!(hosts.len(), 1);
        assert!(hosts.covers("shop.example.com"));
        assert!(!hosts.covers("example.com"));
    }
}
