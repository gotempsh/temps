// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events for pools and claims.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};
use temps_entities::workload_public_ports as claims;

use crate::pool;
use crate::server::Server;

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

/// One port, as an audit entry names it.
#[derive(Debug, Clone, Serialize)]
pub struct AuditedPort {
    pub id: i64,
    pub name: String,
    /// `7777/udp`.
    pub public_port: String,
    pub container_port: i32,
    pub service_name: Option<String>,
}

impl From<&claims::Model> for AuditedPort {
    fn from(claim: &claims::Model) -> Self {
        Self {
            id: claim.id,
            name: claim.name.clone(),
            public_port: format!("{}/{}", claim.public_port, claim.transport.as_str()),
            container_port: claim.container_port,
            service_name: claim.service_name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicPortsClaimedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub workload: String,
    /// `0` is the control plane.
    pub node_id: i32,
    pub ports: Vec<AuditedPort>,
    /// Protections the caller accepted would not apply.
    pub acknowledged_unprotected: bool,
}
impl_audit_operation!(PublicPortsClaimedAudit, "PUBLIC_PORTS_CLAIMED");

#[derive(Debug, Clone, Serialize)]
pub struct PublicPortRemovedAudit {
    pub context: AuditContext,
    pub project_id: i32,
    pub workload: String,
    pub node_id: i32,
    pub port: AuditedPort,
    /// Free already, or waiting for its container to be recreated.
    pub freed: bool,
}
impl_audit_operation!(PublicPortRemovedAudit, "PUBLIC_PORT_REMOVED");

/// A pool, as an audit entry compares it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditedPool {
    pub ranges: String,
    pub publish_address: Option<String>,
    pub public_address: Option<String>,
}

impl From<&Server> for AuditedPool {
    fn from(server: &Server) -> Self {
        Self {
            ranges: pool::describe(&server.ranges),
            publish_address: server.configured_publish_address.clone(),
            public_address: server.configured_public_address.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicPortPoolUpdatedAudit {
    pub context: AuditContext,
    pub node_id: i32,
    pub node_name: String,
    pub previous: AuditedPool,
    pub current: AuditedPool,
}
impl_audit_operation!(PublicPortPoolUpdatedAudit, "PUBLIC_PORT_POOL_UPDATED");
