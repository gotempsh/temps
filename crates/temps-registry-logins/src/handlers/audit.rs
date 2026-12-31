// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Audit events. They name the account and what it is for, never its
//! password: a new one shows as `password_changed`.

use serde::Serialize;
use temps_core::{AuditContext, AuditOperation};

use crate::services::RegistryLogin;

/// What an event says about a login.
#[derive(Debug, Clone, Serialize)]
pub struct AuditedLogin {
    pub name: String,
    pub registry: String,
    pub username: String,
    pub enabled: bool,
    /// `None`: every project.
    pub project_ids: Option<Vec<i32>>,
    pub expires_at: Option<String>,
}

impl From<&RegistryLogin> for AuditedLogin {
    fn from(login: &RegistryLogin) -> Self {
        let row = login.row();
        Self {
            name: row.name.clone(),
            registry: row.registry.clone(),
            username: row.username.clone(),
            enabled: row.enabled,
            project_ids: login.project_ids.clone(),
            expires_at: row.expires_at.map(|at| at.to_rfc3339()),
        }
    }
}

macro_rules! audit_event {
    ($name:ident, $operation:literal, { $($field:ident: $type:ty),* $(,)? }) => {
        #[derive(Debug, Clone, Serialize)]
        pub struct $name {
            pub context: AuditContext,
            pub registry_login_id: i32,
            $(pub $field: $type,)*
        }

        impl AuditOperation for $name {
            fn operation_type(&self) -> String {
                $operation.to_string()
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

audit_event!(RegistryLoginCreatedAudit, "REGISTRY_LOGIN_CREATED", { login: AuditedLogin });
audit_event!(RegistryLoginUpdatedAudit, "REGISTRY_LOGIN_UPDATED", {
    before: AuditedLogin,
    after: AuditedLogin,
    password_changed: bool,
});
audit_event!(RegistryLoginDeletedAudit, "REGISTRY_LOGIN_DELETED", { login: AuditedLogin });
