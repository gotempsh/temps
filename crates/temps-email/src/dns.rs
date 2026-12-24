// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DNS verification utilities for email records

use hickory_resolver::config::{ResolveHosts, ResolverConfig, ResolverOpts, CLOUDFLARE};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::{RData, RecordType};
use hickory_resolver::Resolver;
use tracing::{debug, error, warn};

use crate::providers::DnsRecordStatus;
use temps_dns::{spf, tag_list};

/// DNS verification service for checking email-related DNS records
pub struct DnsVerifier {
    /// `Err` holds why the resolver could not be built (e.g. the platform
    /// TLS configuration is unusable). Every check then reports
    /// [`DnsRecordStatus::Unknown`] instead of the process panicking.
    resolver: Result<Resolver<TokioRuntimeProvider>, String>,
}

impl Default for DnsVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl DnsVerifier {
    /// Create a new DNS verifier using Cloudflare's DNS servers
    pub fn new() -> Self {
        let mut options = ResolverOpts::default();
        options.try_tcp_on_error = true;
        options.use_hosts_file = ResolveHosts::Never;

        // Building from a static, known-valid config only fails when the
        // process environment is fundamentally broken (e.g. no usable TLS
        // configuration); checks then report `Unknown` rather than panicking.
        let resolver = Resolver::builder_with_config(
            ResolverConfig::udp_and_tcp(&CLOUDFLARE),
            TokioRuntimeProvider::default(),
        )
        .with_options(options)
        .build()
        .map_err(|e| {
            error!(
                "Failed to build DNS resolver from static Cloudflare config; email DNS checks will report unknown: {}",
                e
            );
            e.to_string()
        });

        Self { resolver }
    }

    /// The resolver, or `None` (logged with the record being checked) when
    /// it could not be built.
    fn available_resolver(&self, record: &str) -> Option<&Resolver<TokioRuntimeProvider>> {
        match &self.resolver {
            Ok(resolver) => Some(resolver),
            Err(reason) => {
                warn!(
                    "Cannot verify DNS record {}: DNS resolver is unavailable: {}",
                    record, reason
                );
                None
            }
        }
    }

    /// Verify if a TXT record exists with the expected value
    pub async fn verify_txt_record(&self, name: &str, expected_value: &str) -> DnsRecordStatus {
        debug!("Verifying TXT record: {} = {}", name, expected_value);

        let Some(resolver) = self.available_resolver(name) else {
            return DnsRecordStatus::Unknown;
        };
        match resolver.txt_lookup(name).await {
            Ok(lookup) => {
                for record in lookup.answers() {
                    let RData::TXT(txt) = &record.data else {
                        continue;
                    };
                    let txt_data: String = txt
                        .txt_data
                        .iter()
                        .map(|data| String::from_utf8_lossy(data).to_string())
                        .collect();

                    debug!("Found TXT record: {}", txt_data);

                    // Only check that the published record contains the expected value
                    // (DKIM keys/SPF includes are checked as substrings since registrars
                    // sometimes wrap them with extra text). The reverse check —
                    // `expected_value.contains(&txt_data)` — used to also be accepted,
                    // which is a false-positive trap: any short, unrelated TXT record
                    // (e.g. a single stray character) is trivially a substring of a long
                    // expected DKIM key, so a domain could be reported "Verified" with a
                    // DNS record that has nothing to do with the expected value.
                    if txt_matches(&txt_data, expected_value) {
                        return DnsRecordStatus::Verified;
                    }
                }

                // Records found but no match - still pending
                debug!(
                    "TXT records found for {} but no match for expected value",
                    name
                );
                DnsRecordStatus::Pending
            }
            Err(e) => {
                debug!("TXT lookup failed for {}: {}", name, e);
                // Check if it's a NXDOMAIN (record doesn't exist) vs other error
                if e.to_string().contains("no record") || e.to_string().contains("NXDomain") {
                    DnsRecordStatus::Pending
                } else {
                    DnsRecordStatus::Unknown
                }
            }
        }
    }

    /// Verify if a CNAME record exists with the expected value
    /// This is used for DKIM records that are CNAMEs to AWS SES
    pub async fn verify_cname_record(&self, name: &str, expected_value: &str) -> DnsRecordStatus {
        debug!("Verifying CNAME record: {} -> {}", name, expected_value);

        let Some(resolver) = self.available_resolver(name) else {
            return DnsRecordStatus::Unknown;
        };
        match resolver.lookup(name, RecordType::CNAME).await {
            Ok(lookup) => {
                for record in lookup.answers() {
                    if let RData::CNAME(cname) = &record.data {
                        let cname_str = cname.to_string();
                        debug!("Found CNAME record: {}", cname_str);

                        // Remove trailing dot if present
                        let cname_clean = cname_str.trim_end_matches('.');
                        let expected_clean = expected_value.trim_end_matches('.');

                        if cname_clean.eq_ignore_ascii_case(expected_clean) {
                            return DnsRecordStatus::Verified;
                        }
                    }
                }

                debug!(
                    "CNAME records found for {} but no match for expected value",
                    name
                );
                DnsRecordStatus::Pending
            }
            Err(e) => {
                debug!("CNAME lookup failed for {}: {}", name, e);
                DnsRecordStatus::Pending
            }
        }
    }

    /// Verify if an MX record exists with the expected value
    pub async fn verify_mx_record(
        &self,
        name: &str,
        expected_value: &str,
        expected_priority: Option<u16>,
    ) -> DnsRecordStatus {
        debug!(
            "Verifying MX record: {} -> {} (priority: {:?})",
            name, expected_value, expected_priority
        );

        let Some(resolver) = self.available_resolver(name) else {
            return DnsRecordStatus::Unknown;
        };
        match resolver.mx_lookup(name).await {
            Ok(lookup) => {
                for record in lookup.answers() {
                    let RData::MX(mx) = &record.data else {
                        continue;
                    };
                    let exchange = mx.exchange.to_string();
                    let priority = mx.preference;

                    debug!("Found MX record: {} (priority: {})", exchange, priority);

                    // Remove trailing dot if present
                    let exchange_clean = exchange.trim_end_matches('.');
                    let expected_clean = expected_value.trim_end_matches('.');

                    if exchange_clean.eq_ignore_ascii_case(expected_clean) {
                        // If priority is specified, check it too
                        if let Some(exp_priority) = expected_priority {
                            if priority == exp_priority {
                                return DnsRecordStatus::Verified;
                            }
                        } else {
                            return DnsRecordStatus::Verified;
                        }
                    }
                }

                debug!(
                    "MX records found for {} but no match for expected value",
                    name
                );
                DnsRecordStatus::Pending
            }
            Err(e) => {
                debug!("MX lookup failed for {}: {}", name, e);
                DnsRecordStatus::Pending
            }
        }
    }

    /// Verify that the SPF policy live at `domain` authorizes what the policy
    /// `expected` does, by the rules DNS setup uses to decide that it is
    /// already in place ([`temps_dns::spf`]).
    pub async fn verify_spf_record(&self, domain: &str, expected: &str) -> DnsRecordStatus {
        debug!("Verifying SPF record for {} covers {}", domain, expected);

        let Some(resolver) = self.available_resolver(domain) else {
            return DnsRecordStatus::Unknown;
        };
        match resolver.txt_lookup(domain).await {
            Ok(lookup) => {
                let values: Vec<String> = lookup
                    .answers()
                    .iter()
                    .filter_map(|record| match &record.data {
                        RData::TXT(txt) => Some(
                            txt.txt_data
                                .iter()
                                .map(|data| String::from_utf8_lossy(data))
                                .collect(),
                        ),
                        _ => None,
                    })
                    .collect();
                debug!("Found TXT records for {}: {:?}", domain, values);
                spf_status(values.iter().map(String::as_str), expected)
            }
            Err(e) => {
                debug!("SPF lookup failed for {}: {}", domain, e);
                DnsRecordStatus::Pending
            }
        }
    }

    /// Verify a DMARC policy record: a `_dmarc.<domain>` TXT record starting
    /// with `v=DMARC1`. Unlike SPF/DKIM/MX, no provider API publishes or
    /// manages this — it's a plain DNS record the domain owner sets
    /// independently — so callers generate the expected record themselves
    /// and use this purely to check whether it's actually live.
    pub async fn verify_dmarc_record(&self, domain: &str) -> DnsRecordStatus {
        let name = format!("_dmarc.{}", domain);
        debug!("Verifying DMARC record: {}", name);

        let Some(resolver) = self.available_resolver(&name) else {
            return DnsRecordStatus::Unknown;
        };
        match resolver.txt_lookup(&name).await {
            Ok(lookup) => {
                for record in lookup.answers() {
                    let RData::TXT(txt) = &record.data else {
                        continue;
                    };
                    let txt_data: String = txt
                        .txt_data
                        .iter()
                        .map(|data| String::from_utf8_lossy(data).to_string())
                        .collect();

                    debug!("Found TXT record: {}", txt_data);

                    if txt_data.starts_with("v=DMARC1") {
                        return DnsRecordStatus::Verified;
                    }
                }

                debug!("No matching DMARC record found for {}", name);
                DnsRecordStatus::Pending
            }
            Err(e) => {
                debug!("DMARC lookup failed for {}: {}", name, e);
                DnsRecordStatus::Pending
            }
        }
    }
}

/// Whether the TXT value `published` holds `expected`, as text or as the same
/// DKIM key spelled differently, which DNS setup takes as already in place
/// ([`temps_dns::tag_list`]).
fn txt_matches(published: &str, expected: &str) -> bool {
    published.contains(expected) || tag_list::same(published, expected)
}

/// The status of the SPF policy `expected` at a name whose TXT values are
/// `values`.
pub(crate) fn spf_status<'a>(
    values: impl IntoIterator<Item = &'a str>,
    expected: &str,
) -> DnsRecordStatus {
    if spf::authorizes(values, expected) {
        DnsRecordStatus::Verified
    } else {
        DnsRecordStatus::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dkim_key_is_matched_whatever_its_spacing() {
        let expected = "v=DKIM1; k=rsa; p=AbC123";
        for published in [
            expected,
            "v=DKIM1;k=rsa;p=AbC123",
            "v=DKIM1; p=AbC123; k=rsa;",
        ] {
            assert!(txt_matches(published, expected), "{published}");
        }
        for published in ["v=DKIM1; k=rsa; p=abc123", "v=DKIM1; k=rsa; p=", "x", ""] {
            assert!(!txt_matches(published, expected), "{published}");
        }
    }

    #[tokio::test]
    async fn test_dns_verifier_creation() {
        let _verifier = DnsVerifier::new();
        // Just verify it can be created without panicking
    }

    #[tokio::test]
    async fn test_verify_known_txt_record() {
        if std::env::var("TEMPS_NETWORK_TESTS").is_err() {
            println!("Network tests disabled; set TEMPS_NETWORK_TESTS=1 to enable");
            return;
        }
        let verifier = DnsVerifier::new();
        // Test with a known TXT record (Google's SPF)
        let status = verifier
            .verify_spf_record("google.com", "v=spf1 include:_spf.google.com ~all")
            .await;
        assert_eq!(status, DnsRecordStatus::Verified);
    }

    #[tokio::test]
    async fn test_verify_known_mx_record() {
        if std::env::var("TEMPS_NETWORK_TESTS").is_err() {
            println!("Network tests disabled; set TEMPS_NETWORK_TESTS=1 to enable");
            return;
        }
        let verifier = DnsVerifier::new();
        // Test with a known MX record
        let status = verifier
            .verify_mx_record("google.com", "smtp.google.com", None)
            .await;
        // Google's MX records are aspmx.l.google.com, so this should be Pending
        assert!(matches!(
            status,
            DnsRecordStatus::Pending | DnsRecordStatus::Verified
        ));
    }
}
