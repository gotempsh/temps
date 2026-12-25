// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DNS provider implementations
//!
//! This module contains the DNS provider trait definitions and implementations
//! for various DNS providers including Cloudflare, Namecheap, Route53, PowerDNS, etc.

mod addition;
pub mod azure;
pub mod bunny;
pub mod cloudflare;
pub mod credentials;
pub mod digitalocean;
pub mod gcp;
pub mod namecheap;
pub mod pebble;
pub mod powerdns;
pub mod route53;
pub mod scope;
pub mod traits;

// Re-export commonly used types
/// Metadata key a provider fills with when a record last changed (RFC 3339),
/// where it reports one (Cloudflare does).
pub const METADATA_MODIFIED_ON: &str = "modified_on";
/// Metadata key a provider sets to `"true"` on a record it stores but does
/// not serve (Bunny, PowerDNS and Namecheap can disable one). Read it with
/// [`DnsRecord::is_disabled`].
pub const METADATA_DISABLED: &str = "disabled";

pub use addition::RecordAddition;
pub use azure::AzureProvider;
pub use bunny::BunnyProvider;
pub use cloudflare::CloudflareProvider;
pub use credentials::{
    AzureCredentials, BunnyCredentials, CloudflareCredentials, DigitalOceanCredentials,
    GcpCredentials, NamecheapCredentials, PebbleCredentials, PowerDnsCredentials,
    ProviderCredentials, Route53Credentials,
};
pub use digitalocean::DigitalOceanProvider;
pub use gcp::GcpProvider;
pub use namecheap::NamecheapProvider;
pub use pebble::PebbleDnsProvider;
pub use powerdns::PowerDnsProvider;
pub use route53::Route53Provider;
pub use scope::{record_fqdn, RecordScope, ScopedDnsProvider, MAX_RECORD_SCOPE_ENTRIES};
pub use traits::{
    DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord, DnsRecordContent,
    DnsRecordRequest, DnsRecordType, DnsZone, ManualDnsProvider,
};
