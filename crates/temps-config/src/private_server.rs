// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The private server setting: Temps stops the calls it makes on its own.
//!
//! Stored as `private_server` in the settings document and published to
//! [`temps_core::outbound`] whenever the settings cache loads the row, which
//! is what the call sites ask. Off on every installation until an
//! administrator switches it on.

use std::net::IpAddr;

use sea_orm::{DatabaseConnection, EntityTrait};
use serde::{Deserialize, Serialize};
use temps_entities::settings;
use tracing::warn;
use utoipa::ToSchema;

use crate::ConfigServiceError;

/// The key of [`PrivateServerSettings`] in the settings document.
pub const PRIVATE_SERVER_KEY: &str = "private_server";

/// Whether this server stops the calls it makes on its own, and the address
/// it would otherwise have asked a third party for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct PrivateServerSettings {
    /// Stop update checks, usage statistics, list downloads and address
    /// lookups. What an operator connected (a Git provider, certificates,
    /// container images) keeps working.
    pub enabled: bool,
    /// The address DNS records should point at. When it is set, no third
    /// party is asked for it, private or not.
    pub public_address: Option<String>,
}

impl PrivateServerSettings {
    /// The address as one, `None` when unset or (in a hand-edited row)
    /// unreadable.
    pub fn address(&self) -> Option<IpAddr> {
        self.public_address.as_deref()?.trim().parse().ok()
    }

    /// Check and tidy what an administrator sent.
    pub fn validated(self) -> Result<Self, ConfigServiceError> {
        let Some(raw) = self
            .public_address
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(Self {
                public_address: None,
                ..self
            });
        };
        let invalid = |reason: &str| ConfigServiceError::InvalidPublicAddress {
            address: raw.chars().take(64).collect(),
            reason: reason.to_string(),
        };
        let address: IpAddr = raw
            .parse()
            .map_err(|_| invalid("it is not an IPv4 or IPv6 address"))?;
        if address.is_unspecified() || address.is_loopback() || address.is_multicast() {
            return Err(invalid("no other machine can reach that address"));
        }
        Ok(Self {
            public_address: Some(address.to_string()),
            ..self
        })
    }

    /// The setting in a stored settings document. One that is there but does
    /// not parse was written around the API: it is read as private, because
    /// the other reading sends requests an administrator had stopped.
    pub fn from_document(document: &serde_json::Value) -> Self {
        match document.get(PRIVATE_SERVER_KEY) {
            None | Some(serde_json::Value::Null) => Self::default(),
            Some(section) => serde_json::from_value(section.clone()).unwrap_or_else(|error| {
                warn!(%error, "The stored private server setting does not parse; treating this server as private");
                Self {
                    enabled: true,
                    public_address: None,
                }
            }),
        }
    }

    /// Hand the setting to the call sites.
    pub fn publish(&self) {
        temps_core::outbound::set_private_server(self.enabled);
        temps_core::outbound::set_public_address(self.address());
    }
}

/// Read the setting from the settings row and hand it to the call sites. For
/// a process that makes outgoing calls before, or without, loading the
/// settings through [`crate::ConfigService`].
pub async fn publish_stored(
    db: &DatabaseConnection,
) -> Result<PrivateServerSettings, ConfigServiceError> {
    let stored = settings::Entity::find_by_id(1)
        .one(db)
        .await?
        .map(|row| PrivateServerSettings::from_document(&row.data))
        .unwrap_or_default();
    stored.publish();
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_address(address: &str) -> PrivateServerSettings {
        PrivateServerSettings {
            enabled: true,
            public_address: Some(address.to_string()),
        }
    }

    #[test]
    fn an_installation_without_the_setting_is_not_private() {
        let stored = crate::AppSettings::from_json(serde_json::json!({}));
        assert_eq!(stored.private_server, PrivateServerSettings::default());
        assert!(!stored.private_server.enabled);
    }

    #[test]
    fn an_address_is_tidied_and_a_blank_one_is_unset() {
        let saved = with_address(" 203.0.113.7 ").validated().unwrap();
        assert_eq!(saved.public_address.as_deref(), Some("203.0.113.7"));
        assert_eq!(saved.address(), "203.0.113.7".parse().ok());
        let saved = with_address("2001:DB8::1").validated().unwrap();
        assert_eq!(saved.public_address.as_deref(), Some("2001:db8::1"));
        // A private one is fine: a private server may only be reachable there.
        assert!(with_address("10.0.0.4").validated().is_ok());
        assert_eq!(with_address("  ").validated().unwrap().public_address, None);
    }

    #[test]
    fn an_address_nobody_can_reach_is_refused_with_the_reason() {
        for address in [
            "console.example.com",
            "0.0.0.0",
            "127.0.0.1",
            "::1",
            "224.0.0.1",
        ] {
            let error = with_address(address).validated().unwrap_err();
            assert!(error.to_string().contains(address), "{error}");
        }
    }

    /// The key survives another section that does not parse, and one that
    /// itself does not parse never turns the calls back on.
    #[test]
    fn a_malformed_document_never_reopens_a_private_server() {
        let stored = crate::AppSettings::from_json(serde_json::json!({
            "multi_node": 7,
            "private_server": {"enabled": true, "public_address": "203.0.113.7"}
        }));
        assert!(stored.private_server.enabled);
        assert_eq!(stored.private_server.address(), "203.0.113.7".parse().ok());
        let stored = crate::AppSettings::from_json(serde_json::json!({"private_server": "yes"}));
        assert!(stored.private_server.enabled);
    }

    #[test]
    fn a_hand_edited_address_is_ignored_rather_than_used() {
        assert_eq!(with_address("not an address").address(), None);
    }
}
