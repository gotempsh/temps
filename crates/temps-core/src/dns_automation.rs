// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Authorization seam for unattended DNS mutations.
//!
//! DNS provider credentials can modify production infrastructure. Human API
//! access is protected separately by `temps-auth` permissions; this module
//! governs background work, where no authenticated principal exists.
//!
//! The operator opts a zone into unattended changes by turning on automatic
//! DNS for it (`dns_managed_domains.auto_manage`, which takes the
//! `dns_automation:write` permission). Callers only resolve a provider for
//! such a zone, and check that the batch is exactly the ACME DNS-01 TXT
//! records of the domain inside that zone, before they ask the gate.
//!
//! The gate is fail-closed until startup resolves it: a policy plugin may
//! claim it, and once every plugin has had that chance the server installs
//! [`ZoneOptInPolicy`] in a slot nobody claimed
//! ([`DnsAutomationGateSlot::install_default`]), which takes that opt-in as
//! the whole policy.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The only background DNS purpose currently supported by Temps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DnsAutomationPurpose {
    AcmeDns01,
}

/// Exact DNS replacement authorized for an unattended operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsAutomationMutation {
    pub record_type: String,
    pub name: String,
    pub value: String,
}

/// Context for an unattended ACME DNS-01 mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsAutomationRequest {
    pub purpose: DnsAutomationPurpose,
    pub domain: String,
    pub zone: String,
    pub provider_id: i32,
    pub provider_name: String,
    /// Each entry means replace stale values at this exact name, then publish
    /// the supplied value. No broader zone mutation is authorized.
    pub mutations: Vec<DnsAutomationMutation>,
}

/// Result of evaluating an unattended DNS mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsAutomationDecision {
    Allow,
    Deny { reason: String },
}

/// Typed failure returned when an automation policy cannot be evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DnsAutomationError {
    #[error(
        "DNS automation policy evaluation failed for provider {provider_id} ({provider_name}), domain {domain}, zone {zone}: {reason}"
    )]
    PolicyEvaluationFailed {
        provider_id: i32,
        provider_name: String,
        domain: String,
        zone: String,
        reason: String,
    },
}

impl DnsAutomationError {
    pub fn policy_evaluation_failed(
        request: &DnsAutomationRequest,
        reason: impl Into<String>,
    ) -> Self {
        Self::PolicyEvaluationFailed {
            provider_id: request.provider_id,
            provider_name: request.provider_name.clone(),
            domain: request.domain.clone(),
            zone: request.zone.clone(),
            reason: reason.into(),
        }
    }
}

/// Policy extension point for unattended DNS mutations.
#[async_trait]
pub trait DnsAutomationGate: Send + Sync {
    async fn authorize(
        &self,
        request: &DnsAutomationRequest,
    ) -> Result<DnsAutomationDecision, DnsAutomationError>;
}

/// Deferred, write-once gate used across the plugin registration boundary.
///
/// Core services are constructed before optional plugins register. They keep
/// this slot, while a policy plugin may claim it later. An unclaimed slot
/// denies automation, so nothing is allowed before policy registration has
/// finished; startup then installs the default policy with
/// [`Self::install_default`] when no plugin claimed the slot.
#[derive(Default)]
pub struct DnsAutomationGateSlot {
    gate: OnceLock<Arc<dyn DnsAutomationGate>>,
}

impl DnsAutomationGateSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install the process-wide DNS automation policy. Only the first caller
    /// succeeds; later callers receive their gate back unchanged.
    pub fn set(&self, gate: Arc<dyn DnsAutomationGate>) -> Result<(), Arc<dyn DnsAutomationGate>> {
        self.gate.set(gate)
    }

    /// Install [`ZoneOptInPolicy`] unless a plugin claimed the slot. Call once
    /// every plugin has registered and initialised. Returns whether the
    /// default was installed.
    pub fn install_default(&self) -> bool {
        self.gate.set(Arc::new(ZoneOptInPolicy)).is_ok()
    }
}

#[async_trait]
impl DnsAutomationGate for DnsAutomationGateSlot {
    async fn authorize(
        &self,
        request: &DnsAutomationRequest,
    ) -> Result<DnsAutomationDecision, DnsAutomationError> {
        let Some(gate) = self.gate.get() else {
            return Ok(DnsAutomationDecision::Deny {
                reason: "the DNS automation policy is not installed yet".to_string(),
            });
        };

        gate.authorize(request).await
    }
}

/// The policy installed when no plugin claims the slot: an ACME DNS-01 request is
/// allowed, because its caller resolved the provider through a zone the
/// operator put under automatic DNS management and validated that the batch
/// holds only that domain's `_acme-challenge` TXT records.
pub struct ZoneOptInPolicy;

#[async_trait]
impl DnsAutomationGate for ZoneOptInPolicy {
    async fn authorize(
        &self,
        request: &DnsAutomationRequest,
    ) -> Result<DnsAutomationDecision, DnsAutomationError> {
        Ok(match request.purpose {
            DnsAutomationPurpose::AcmeDns01 => DnsAutomationDecision::Allow,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AllowGate;

    #[async_trait]
    impl DnsAutomationGate for AllowGate {
        async fn authorize(
            &self,
            _request: &DnsAutomationRequest,
        ) -> Result<DnsAutomationDecision, DnsAutomationError> {
            Ok(DnsAutomationDecision::Allow)
        }
    }

    fn request() -> DnsAutomationRequest {
        DnsAutomationRequest {
            purpose: DnsAutomationPurpose::AcmeDns01,
            domain: "example.com".to_string(),
            zone: "example.com".to_string(),
            provider_id: 7,
            provider_name: "production-dns".to_string(),
            mutations: vec![DnsAutomationMutation {
                record_type: "TXT".to_string(),
                name: "_acme-challenge.example.com".to_string(),
                value: "challenge-token".to_string(),
            }],
        }
    }

    struct DenyGate;

    #[async_trait]
    impl DnsAutomationGate for DenyGate {
        async fn authorize(
            &self,
            _request: &DnsAutomationRequest,
        ) -> Result<DnsAutomationDecision, DnsAutomationError> {
            Ok(DnsAutomationDecision::Deny {
                reason: "stricter policy".to_string(),
            })
        }
    }

    #[tokio::test]
    async fn unclaimed_slot_denies_automation() {
        let slot = DnsAutomationGateSlot::new();
        let decision = slot.authorize(&request()).await.unwrap();

        assert!(matches!(decision, DnsAutomationDecision::Deny { .. }));
    }

    #[tokio::test]
    async fn the_default_policy_allows_acme_dns01_for_an_opted_in_zone() {
        let slot = DnsAutomationGateSlot::new();
        assert!(slot.install_default());

        assert_eq!(
            slot.authorize(&request()).await.unwrap(),
            DnsAutomationDecision::Allow
        );
    }

    #[tokio::test]
    async fn the_default_never_replaces_a_claimed_stricter_policy() {
        let slot = DnsAutomationGateSlot::new();
        assert!(slot.set(Arc::new(DenyGate)).is_ok());
        assert!(!slot.install_default());

        assert!(matches!(
            slot.authorize(&request()).await.unwrap(),
            DnsAutomationDecision::Deny { .. }
        ));
    }

    #[tokio::test]
    async fn claimed_slot_delegates_to_registered_gate() {
        let slot = DnsAutomationGateSlot::new();
        assert!(slot.set(Arc::new(AllowGate)).is_ok());

        assert_eq!(
            slot.authorize(&request()).await.unwrap(),
            DnsAutomationDecision::Allow
        );
    }

    #[test]
    fn slot_cannot_be_replaced_after_it_is_claimed() {
        let slot = DnsAutomationGateSlot::new();
        assert!(slot.set(Arc::new(AllowGate)).is_ok());
        assert!(slot.set(Arc::new(AllowGate)).is_err());
    }

    #[test]
    fn policy_error_carries_provider_and_zone_context() {
        let request = request();
        let error = DnsAutomationError::policy_evaluation_failed(&request, "policy store offline");

        assert!(matches!(
            error,
            DnsAutomationError::PolicyEvaluationFailed {
                provider_id: 7,
                ref provider_name,
                ref domain,
                ref zone,
                ref reason,
            } if provider_name == "production-dns"
                && domain == "example.com"
                && zone == "example.com"
                && reason == "policy store offline"
        ));
    }
}
