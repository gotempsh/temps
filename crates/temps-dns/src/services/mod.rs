// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! DNS services
//!
//! This module contains two unrelated services:
//!
//! - **External-facing** (`provider_service`, `record_service`): manages DNS
//!   records at third-party providers (Cloudflare, Route53, …) for user
//!   domains.
//! - **Internal-facing** (`dns_registry`): authoritative store for the
//!   `*.temps.local` zone served by per-node Hickory resolvers (ADR-011).
//!
//! They share zero code and serve completely different traffic. The crate
//! is the natural home for both because they share the *DNS* concept, but
//! consumers should import from the specific submodule they need.

pub mod address_follow;
pub mod deployment_publisher;
pub mod dns_registry;
pub mod domain_delivery;
pub mod hostname_sync;
pub mod managed_records;
pub mod observability;
pub mod provider_service;
#[cfg(test)]
mod provider_telemetry_tests;
pub mod record_service;

pub use address_follow::{ServiceAddressDrift, ServiceAddressFollowError, ServiceAddressFollower};
pub use deployment_publisher::DeploymentDnsPublisher;
pub use dns_registry::{
    cluster_member_fqdn, ChangeSet, DnsRegistry, DnsRegistryError, EndpointDraft, MemberFollow,
    OwnerKind, RecordType, ResolverHealth, StaleResolver, ZoneSnapshot, CLUSTER_MEMBER_RECORD_TTL,
};
pub use hostname_sync::{HostChange, HostnameModeResult, RecordChange};
pub use managed_records::{
    ManagedDnsRecordService, OwnershipScope, RecordOwnership, RecordSnapshot,
};
pub use provider_service::{
    AddManagedDomainRequest, CreateProviderRequest, DnsProviderService, UpdateManagedDomainRequest,
    UpdateProviderRequest,
};
pub use record_service::{DnsOperationResult, DnsRecordService, ManualDnsInstructions};
