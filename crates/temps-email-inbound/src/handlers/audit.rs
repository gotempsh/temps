// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for receiving-email changes. Mail content never appears here.

use serde::Serialize;
pub use temps_core::AuditContext;
use temps_core::AuditOperation;

macro_rules! impl_audit_operation {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
            }

            fn user_id(&self) -> Option<i32> {
                Some(self.context.user_id)
            }

            fn ip_address(&self) -> Option<String> {
                self.context.ip_address.clone()
            }

            fn user_agent(&self) -> &str {
                &self.context.user_agent
            }

            fn serialize(&self) -> temps_core::AuditResult<String> {
                temps_core::serialize_audit_operation(self)
            }
        }
    };
}

/// Setup ran (first time, or "Check again").
#[derive(Debug, Clone, Serialize)]
pub struct InboundDomainSetupAudit {
    pub context: AuditContext,
    pub inbound_domain_id: i32,
    pub email_domain_id: i32,
    pub domain: String,
    pub status: String,
    pub rule_set_name: Option<String>,
    pub rule_set_owned_by_temps: bool,
    pub bucket: Option<String>,
    pub topic_arn: Option<String>,
    pub retention_days: i32,
}
impl_audit_operation!(InboundDomainSetupAudit, "EMAIL_INBOUND_DOMAIN_SETUP");

#[derive(Debug, Clone, Serialize)]
pub struct InboundDomainUpdatedAudit {
    pub context: AuditContext,
    pub inbound_domain_id: i32,
    pub domain: String,
    pub old_retention_days: i32,
    pub new_retention_days: i32,
}
impl_audit_operation!(InboundDomainUpdatedAudit, "EMAIL_INBOUND_DOMAIN_UPDATED");

#[derive(Debug, Clone, Serialize)]
pub struct InboundDomainDeletedAudit {
    pub context: AuditContext,
    pub inbound_domain_id: i32,
    pub domain: String,
    pub left_in_aws: Vec<String>,
}
impl_audit_operation!(InboundDomainDeletedAudit, "EMAIL_INBOUND_DOMAIN_DELETED");

#[derive(Debug, Clone, Serialize)]
pub struct InboundRoundTripStartedAudit {
    pub context: AuditContext,
    pub inbound_domain_id: i32,
    pub probe_id: String,
    pub recipient: String,
}
impl_audit_operation!(
    InboundRoundTripStartedAudit,
    "EMAIL_INBOUND_ROUND_TRIP_STARTED"
);

#[derive(Debug, Clone, Serialize)]
pub struct InboundAddressCreatedAudit {
    pub context: AuditContext,
    pub address_id: i32,
    pub inbound_domain_id: i32,
    pub project_id: i32,
    pub local_part: String,
    pub deliver_suspicious: bool,
}
impl_audit_operation!(InboundAddressCreatedAudit, "EMAIL_INBOUND_ADDRESS_CREATED");

#[derive(Debug, Clone, Serialize)]
pub struct InboundAddressUpdatedAudit {
    pub context: AuditContext,
    pub address_id: i32,
    pub project_id: i32,
    pub local_part: String,
    pub old_name: Option<String>,
    pub new_name: Option<String>,
    pub old_deliver_suspicious: bool,
    pub new_deliver_suspicious: bool,
}
impl_audit_operation!(InboundAddressUpdatedAudit, "EMAIL_INBOUND_ADDRESS_UPDATED");

#[derive(Debug, Clone, Serialize)]
pub struct InboundAddressDeletedAudit {
    pub context: AuditContext,
    pub address_id: i32,
    pub project_id: i32,
    pub local_part: String,
}
impl_audit_operation!(InboundAddressDeletedAudit, "EMAIL_INBOUND_ADDRESS_DELETED");
