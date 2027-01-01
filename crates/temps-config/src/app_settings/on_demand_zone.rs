// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The zone on-demand TLS issues certificates in (ADR-018): the proxy's gate
//! admits a hostname only when it is a direct subdomain of it, and the
//! reachability check of a generated address's certificate asks the same.

use super::ip_names::names_inside_address;
use super::AppSettings;

/// Why on-demand TLS issues nothing on this install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDemandZoneUnavailable {
    /// `on_demand_tls.enabled` is off.
    Disabled,
    /// The external URL names this machine: Let's Encrypt cannot reach it for
    /// the HTTP-01 challenge.
    LoopbackExternalUrl,
    /// No explicit zone, no `*.sslip.io` external URL and no public preview
    /// domain to derive one from.
    NoZone,
}

impl AppSettings {
    /// The zone on-demand TLS issues certificates in, or why there is none.
    pub fn on_demand_zone(&self) -> Result<String, OnDemandZoneUnavailable> {
        if !self.on_demand_tls.enabled {
            return Err(OnDemandZoneUnavailable::Disabled);
        }
        if self
            .external_url
            .as_deref()
            .is_some_and(external_url_is_loopback)
        {
            return Err(OnDemandZoneUnavailable::LoopbackExternalUrl);
        }
        derive_zone(
            self.on_demand_tls.zone.as_deref(),
            self.external_url.as_deref(),
            Some(self.preview_domain.as_str()),
        )
        .ok_or(OnDemandZoneUnavailable::NoZone)
    }
}

/// Whether `host` is a direct (single-label) subdomain of `zone`, ignoring
/// ASCII case and a trailing dot: `myapp.<zone>` passes; `<zone>` itself and
/// `deep.sub.<zone>` do not. Allocates nothing, so the proxy can ask it per
/// request.
pub fn zone_admits(zone: &str, host: &str) -> bool {
    let zone = zone.trim().trim_end_matches('.');
    let host = host.trim_end_matches('.');
    if zone.is_empty() || host.len() <= zone.len() + 1 {
        return false;
    }
    let split = host.len() - zone.len();
    let (Some(label_and_dot), Some(tail)) = (host.get(..split), host.get(split..)) else {
        return false;
    };
    let Some(label) = label_and_dot.strip_suffix('.') else {
        return false;
    };
    tail.eq_ignore_ascii_case(zone) && !label.is_empty() && !label.contains('.')
}

/// Returns true if `external_url` resolves to a loopback host (local mode).
/// On-demand TLS is purposeless there — Let's Encrypt cannot reach `127.0.0.1`
/// for the HTTP-01 challenge (ADR §6).
pub(crate) fn external_url_is_loopback(external_url: &str) -> bool {
    let trimmed = external_url.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Prefer the typed `url::Host` so a bracketed IPv6 literal (`[::1]`) parses as
    // an address rather than a string with brackets. Fall back to a best-effort
    // substring check on the raw input if URL parsing fails entirely.
    if let Ok(parsed) = url::Url::parse(trimmed) {
        match parsed.host() {
            Some(url::Host::Ipv4(addr)) => return addr.is_loopback(),
            Some(url::Host::Ipv6(addr)) => return addr.is_loopback(),
            Some(url::Host::Domain(host)) => {
                let host_lc = host.to_ascii_lowercase();
                if host_lc == "localhost" || host_lc.ends_with(".localhost") {
                    return true;
                }
                // 127.0.0.1.sslip.io and friends — local-mode sslip.io maps to
                // loopback (both dotted and dashed sslip.io encodings).
                return host_lc.starts_with("127.0.0.1") || host_lc.contains("127-0-0-1");
            }
            None => {}
        }
    }

    let host_lc = trimmed.to_ascii_lowercase();
    if host_lc == "localhost" || host_lc.ends_with(".localhost") {
        return true;
    }
    if host_lc.starts_with("127.0.0.1") || host_lc.contains("127-0-0-1") {
        return true;
    }
    host_lc
        .parse::<std::net::IpAddr>()
        .map(|addr| addr.is_loopback())
        .unwrap_or(false)
}

/// Derive the on-demand zone (the allowlist suffix the gate matches direct
/// subdomains against). Resolution order (ADR §2 / §6):
///   1. explicit `settings.on_demand_tls.zone` (operator opt-in for custom
///      domains, or a precomputed sslip.io zone written by `temps setup`);
///   2. auto-derived `<ip>.sslip.io` suffix from a `*.sslip.io` `external_url`;
///   3. the `preview_domain`, when it is a public name. Environment URLs are
///      direct subdomains of it, so a custom base domain works without a
///      separate zone setting. Loopback names (`localho.st`, `localhost`,
///      `127.0.0.1…`) never qualify, nor do names for a private address
///      (`192-168-1-20.sslip.io`): Let's Encrypt cannot reach them.
///
/// Returns `None` when no zone can be derived — the caller then disables the
/// feature (an empty zone makes the gate reject all SNI anyway).
fn derive_zone(
    configured_zone: Option<&str>,
    external_url: Option<&str>,
    preview_domain: Option<&str>,
) -> Option<String> {
    if let Some(zone) = configured_zone
        .map(|z| z.trim().trim_end_matches('.'))
        .filter(|z| !z.is_empty())
    {
        return Some(zone.to_ascii_lowercase());
    }

    // Auto-derive from external_url when it is a sslip.io URL.
    if let Some(zone) = sslip_zone_from_external_url(external_url) {
        return Some(zone);
    }

    public_preview_domain(preview_domain)
}

/// The console/base host on a sslip.io install IS the zone itself
/// (`<ip>.sslip.io`), e.g. external_url `https://1.2.3.4.sslip.io` → zone
/// `1.2.3.4.sslip.io`. App hostnames are `<app>.1.2.3.4.sslip.io`.
fn sslip_zone_from_external_url(external_url: Option<&str>) -> Option<String> {
    let external = external_url?.trim();
    if external.is_empty() {
        return None;
    }
    let host = match url::Url::parse(external) {
        Ok(u) => u.host_str().map(|h| h.to_string()),
        Err(_) => Some(external.to_string()),
    }?;
    let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
    host_lc.ends_with("sslip.io").then_some(host_lc)
}

/// Whether `domain` is a public DNS name, spelled the way it is stored: one
/// certificates can be issued under. Stricter than what an operator's own
/// preview domain needs to become a zone.
pub fn is_public_app_domain(domain: &str) -> bool {
    public_preview_domain(Some(domain)).as_deref() == Some(domain)
        && crate::onboarding::domain_problem(domain).is_none()
        && crate::public_ingress::unroutable_host_reason(domain).is_none()
}

/// The preview domain as a zone, or `None` when it cannot be a public one.
fn public_preview_domain(preview_domain: Option<&str>) -> Option<String> {
    let domain = preview_domain?
        .trim()
        .trim_start_matches("*.")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let is_loopback = domain == "localhost"
        || domain.ends_with(".localhost")
        || domain == "localho.st"
        || domain.ends_with(".localho.st")
        || domain.starts_with("127.")
        || domain.contains("127-0-0-1");
    let is_bare_dns_name = domain.contains('.')
        && !domain.is_empty()
        && domain.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        // No top-level domain is a number: this is an IP address.
        && !domain
            .rsplit('.')
            .next()
            .is_some_and(|last| last.chars().all(|c| c.is_ascii_digit()));
    (is_bare_dns_name && !is_loopback && !names_inside_address(&domain)).then_some(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection() {
        assert!(external_url_is_loopback("http://127.0.0.1.sslip.io"));
        assert!(external_url_is_loopback("https://127.0.0.1.sslip.io:8080"));
        assert!(external_url_is_loopback("http://localhost"));
        assert!(external_url_is_loopback("http://localhost:3000"));
        assert!(external_url_is_loopback("http://127.0.0.1"));
        assert!(external_url_is_loopback("http://127.0.0.1:8080"));
        assert!(external_url_is_loopback("http://[::1]:8080"));

        assert!(!external_url_is_loopback("https://1.2.3.4.sslip.io"));
        assert!(!external_url_is_loopback("https://paas.example.com"));
        assert!(!external_url_is_loopback(""));
    }

    #[test]
    fn zone_from_explicit_setting_wins() {
        let zone = derive_zone(
            Some("  Apps.Example.COM. "),
            Some("https://1.2.3.4.sslip.io"),
            None,
        );
        // Trimmed, trailing-dot-stripped, lowercased.
        assert_eq!(zone.as_deref(), Some("apps.example.com"));
    }

    #[test]
    fn zone_auto_derived_from_sslip_external_url() {
        let zone = derive_zone(None, Some("https://1.2.3.4.sslip.io"), None);
        assert_eq!(zone.as_deref(), Some("1.2.3.4.sslip.io"));
    }

    #[test]
    fn zone_auto_derived_strips_port_and_lowercases() {
        let zone = derive_zone(None, Some("http://1.2.3.4.SSLIP.IO:8080"), None);
        assert_eq!(zone.as_deref(), Some("1.2.3.4.sslip.io"));
    }

    #[test]
    fn zone_none_for_custom_domain_without_explicit_setting() {
        // A custom domain with no explicit zone cannot be auto-derived — the
        // operator must opt in. The caller disables the feature in this case.
        let zone = derive_zone(None, Some("https://paas.example.com"), None);
        assert_eq!(zone, None);
    }

    #[test]
    fn a_public_app_domain_is_a_complete_dns_name_anyone_can_resolve() {
        let longest = format!("{}.example.com", "a".repeat(63));
        for domain in ["k3x9mw.apps.example.com", "example.com", &longest] {
            assert!(is_public_app_domain(domain), "{domain}");
        }
        let too_long = format!("{}.example.com", "a".repeat(64));
        for domain in [
            "apps.internal",
            "apps.local",
            "-apps.example.com",
            "apps-.example.com",
            "Apps.example.com",
            "*.apps.example.com",
            "apps.example.com.",
            "203.0.113.5",
            "localho.st",
            "example",
            "",
            &too_long,
        ] {
            assert!(!is_public_app_domain(domain), "{domain}");
        }
    }

    #[test]
    fn zone_falls_back_to_a_public_preview_domain() {
        let zone = derive_zone(
            None,
            Some("https://paas.example.com"),
            Some(" Apps.Example.com "),
        );
        assert_eq!(zone.as_deref(), Some("apps.example.com"));
    }

    #[test]
    fn zone_prefers_sslip_external_url_over_preview_domain() {
        let zone = derive_zone(
            None,
            Some("https://1.2.3.4.sslip.io"),
            Some("apps.example.com"),
        );
        assert_eq!(zone.as_deref(), Some("1.2.3.4.sslip.io"));
    }

    #[test]
    fn zone_never_derived_from_a_loopback_preview_domain() {
        for preview in [
            "localho.st",
            "apps.localho.st",
            "localhost",
            "app.localhost",
            "127.0.0.1.sslip.io",
            "127-0-0-1.sslip.io",
            // Resolves everywhere, answers only inside: nothing can be issued.
            "192-168-1-20.sslip.io",
            "10.0.0.4.sslip.io",
            "",
            "no-dot",
            "203.0.113.5",
            "bad host.example.com",
            "https://apps.example.com",
        ] {
            let zone = derive_zone(None, None, Some(preview));
            assert_eq!(zone, None, "preview domain {preview:?} must not be a zone");
        }
    }

    #[test]
    fn zone_strips_wildcard_prefix_from_preview_domain() {
        let zone = derive_zone(None, None, Some("*.apps.example.com"));
        assert_eq!(zone.as_deref(), Some("apps.example.com"));
    }

    #[test]
    fn zone_none_when_nothing_configured() {
        assert_eq!(derive_zone(None, None, None), None);
    }

    #[test]
    fn zone_empty_explicit_falls_through_to_external_url() {
        // An empty/whitespace explicit zone is treated as "not set", so a
        // sslip.io external_url still auto-derives.
        let zone = derive_zone(Some("   "), Some("https://5.6.7.8.sslip.io"), None);
        assert_eq!(zone.as_deref(), Some("5.6.7.8.sslip.io"));
    }

    #[test]
    fn the_settings_say_why_there_is_no_zone() {
        let mut settings = AppSettings {
            preview_domain: "apps.example.com".to_string(),
            external_url: Some("https://console.example.com".to_string()),
            ..AppSettings::default()
        };
        // A new install starts with it on; one that predates the setting,
        // or whose operator switched it off, issues nothing.
        settings.on_demand_tls.enabled = false;
        assert_eq!(
            settings.on_demand_zone(),
            Err(OnDemandZoneUnavailable::Disabled)
        );
        settings.on_demand_tls.enabled = true;
        assert_eq!(settings.on_demand_zone().as_deref(), Ok("apps.example.com"));
        settings.external_url = Some("http://localhost:8080".to_string());
        assert_eq!(
            settings.on_demand_zone(),
            Err(OnDemandZoneUnavailable::LoopbackExternalUrl)
        );
        settings.external_url = Some("https://console.example.com".to_string());
        settings.preview_domain = "localho.st".to_string();
        assert_eq!(
            settings.on_demand_zone(),
            Err(OnDemandZoneUnavailable::NoZone)
        );
    }

    #[test]
    fn a_zone_admits_only_its_direct_subdomains() {
        assert!(zone_admits("apps.example.com", "shop.apps.example.com"));
        assert!(zone_admits("apps.example.com.", "Shop.Apps.Example.COM."));
        assert!(!zone_admits("apps.example.com", "apps.example.com"));
        assert!(!zone_admits("apps.example.com", "a.b.apps.example.com"));
        assert!(!zone_admits("apps.example.com", ".apps.example.com"));
        assert!(!zone_admits("apps.example.com", "shopapps.example.com"));
        assert!(!zone_admits("", "shop.apps.example.com"));
        assert!(!zone_admits("apps.example.com", "shop.apps.example.org"));
    }
}
