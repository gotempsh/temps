// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DNS service for Temps
//!
//! This crate provides DNS provider management capabilities for automatic DNS record configuration.
//!
//! # Features
//!
//! - **Multiple DNS Providers**: Support for Cloudflare, Namecheap, and more
//! - **Automatic DNS Management**: Automatically configure DNS records for domains
//! - **Secure Credential Storage**: Encrypted API credentials using AES-256-GCM
//! - **Manual Fallback**: When automatic management isn't available, provides instructions
//!
//! # Supported Providers
//!
//! - **Cloudflare**: Full support for zone management and all record types
//! - **Namecheap**: Support via XML API (requires whitelisted IP)
//! - **Route53**: (Planned) AWS Route 53 support
//! - **DigitalOcean**: (Planned) DigitalOcean DNS support
//! - **deSEC**: Token-authenticated DNS management and DNS-01 automation
//! - **PowerDNS**: Self-hosted PowerDNS Authoritative Server via its HTTP API
//!
//! # Usage
//!
//! The main entry point for other crates is the `DnsRecordService` which provides
//! a simple interface for setting DNS records:
//!
//! ```ignore
//! use temps_dns::DnsRecordService;
//!
//! // Check if automatic management is available
//! let can_manage = dns_service.can_auto_manage("example.com").await?;
//!
//! // Set an A record (automatically if possible, manual instructions otherwise)
//! let result = dns_service.set_a_record("example.com", "192.0.2.1", Some(300)).await?;
//!
//! if result.automatic {
//!     println!("DNS record set automatically");
//! } else {
//!     println!("Manual setup required: {:?}", result.manual_instructions);
//! }
//! ```

pub mod cp_dns_report;
pub mod cp_resolver;
pub mod errors;
pub mod handlers;
pub mod ownership;
pub mod plugin;
pub mod providers;
pub mod proxy_sync;
pub mod services;

// Re-export main types
pub use cp_dns_report::{control_plane_report, ControlPlaneDnsReporter, CP_REPORT_INTERVAL};
pub use cp_resolver::{
    control_plane_resolver_unsupported, probe_control_plane_resolver, start_control_plane_resolver,
    start_control_plane_resolver_with_config, ControlPlaneResolver, OverlayDnsSlot,
};
pub use errors::DnsError;
pub use ownership::{registry_record_name, OwnershipMarker, OWNERSHIP_REGISTRY_PREFIX};
pub use plugin::DnsPlugin;
pub use providers::{
    BunnyCredentials, BunnyProvider, CloudflareCredentials, CloudflareProvider, DeSecCredentials,
    DeSecProvider, DnsProvider, DnsProviderCapabilities, DnsProviderType, DnsRecord,
    DnsRecordContent, DnsRecordRequest, DnsRecordType, DnsZone, ManualDnsProvider,
    NamecheapCredentials, NamecheapProvider, PebbleCredentials, PebbleDnsProvider,
    ProviderCredentials, RecordScope, ScopedDnsProvider,
};
pub use proxy_sync::{proxy_dns_sync_router, start_proxy_dns_sync_service, ProxyDnsSyncError};
pub use services::observability::{DnsObservabilityError, DnsObservabilityService};
pub use services::{
    cluster_member_fqdn, ChangeSet, DeploymentDnsPublisher, DnsOperationResult, DnsProviderService,
    DnsRecordService, DnsRegistry, DnsRegistryError, EndpointDraft, ManagedDnsRecordService,
    ManualDnsInstructions, MemberFollow, OwnerKind as InternalOwnerKind, OwnershipScope,
    RecordOwnership, RecordSnapshot, RecordType as InternalRecordType, ResolverHealth,
    ServiceAddressDrift, ServiceAddressFollowError, ServiceAddressFollower, StaleResolver,
    ZoneSnapshot, CLUSTER_MEMBER_RECORD_TTL,
};
pub use temps_node_dns::{open_dns_policy_slot, DnsPolicySlot};
