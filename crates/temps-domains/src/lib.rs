// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! domains services and utilities

pub mod address_record;
pub mod dns_provider;
pub mod domain_service;
pub mod failure_cause;
pub mod handlers;
pub mod plugin;
pub mod tls;

// Re-export commonly used types
pub use dns_provider::{
    create_dns_provider_from_settings, CloudflareDnsProvider, DnsProviderService, DummyDnsProvider,
    ManualDnsProvider,
};

pub use tls::{
    Certificate, CertificateFilter, CertificateProvider, CertificateRepository, CertificateStatus,
    ChallengeType, DefaultCertificateRepository, LetsEncryptProvider, TlsError, TlsService,
    TlsServiceBuilder,
};

// Export plugin
pub use plugin::DomainsPlugin;

// Export handlers state for use in other contexts
pub use handlers::{configure_routes, DomainAppState};

// Export domain service
pub use domain_service::{
    find_domain_row_by_name, normalize_domain_name, take_canonical_name, ChallengeData,
    CreatedDomainRemoval, Dns01Automation, Dns01ManualReason, Dns01Outcome, Dns01Policy,
    Dns01PropagationCheck, Dns01ProviderSource, DomainService, DomainServiceError,
    FoundOrCreatedDomain,
};
pub use failure_cause::CertFailureCause;

// Keep the old TlsService available temporarily for backward compatibility
// This can be removed once all code is migrated to use the new abstracted version
pub use tls::service::TlsService as NewTlsService;
