// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The private server setting: Temps stops the calls it makes on its own.
//!
//! Stored as `private_server` in the settings document and published to
//! [`temps_core::outbound`] whenever the settings cache loads the row, which
//! is what the call sites ask. Off on every installation until an
//! administrator switches it on.

use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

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
        self.publish_if(None);
    }

    /// Hand a setting read from the database to the call sites, unless they
    /// were given another one since `seen` ([`published_changes`], taken
    /// before the read). A process can hold several settings caches, and an
    /// older read of one must not undo what another has published.
    pub(crate) fn publish_read_since(&self, seen: u64) {
        self.publish_if(Some(seen));
    }

    fn publish_if(&self, seen: Option<u64>) {
        let mut published = published();
        if published.accept(self, seen) {
            // Still holding the lock, so two publications cannot interleave.
            temps_core::outbound::set_private_server(self.enabled);
            temps_core::outbound::set_public_address(self.address());
        }
    }
}

/// What to change of the setting. What is `None` stays as it is stored, so
/// two administrators changing different things do not undo each other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivateServerChange {
    pub enabled: Option<bool>,
    /// `Some(None)` forgets the address.
    pub public_address: Option<Option<String>>,
}

impl PrivateServerChange {
    /// The stored setting with this change made. Only a changed address is
    /// checked: a stored one that no longer passes must not stop an
    /// administrator from making the server private.
    pub(crate) fn apply(
        &self,
        stored: &PrivateServerSettings,
    ) -> Result<PrivateServerSettings, ConfigServiceError> {
        let enabled = self.enabled.unwrap_or(stored.enabled);
        match &self.public_address {
            None => Ok(PrivateServerSettings {
                enabled,
                public_address: stored.public_address.clone(),
            }),
            Some(public_address) => PrivateServerSettings {
                enabled,
                public_address: public_address.clone(),
            }
            .validated(),
        }
    }
}

/// The setting this process applies, and how often it changed.
struct Published {
    changes: u64,
    setting: Option<PrivateServerSettings>,
}

impl Published {
    /// Whether `setting` replaces the published one: it differs, and nothing
    /// else was published since `seen`.
    fn accept(&mut self, setting: &PrivateServerSettings, seen: Option<u64>) -> bool {
        if seen.is_some_and(|seen| seen != self.changes) || self.setting.as_ref() == Some(setting) {
            return false;
        }
        self.setting = Some(setting.clone());
        self.changes = self.changes.wrapping_add(1);
        true
    }
}

static PUBLISHED: Mutex<Published> = Mutex::new(Published {
    changes: 0,
    setting: None,
});

fn published() -> MutexGuard<'static, Published> {
    PUBLISHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How often the published setting changed. Read before the settings row, for
/// [`PrivateServerSettings::publish_read_since`].
pub(crate) fn published_changes() -> u64 {
    published().changes
}

/// Read the setting from the settings row and hand it to the call sites. For
/// a process that makes outgoing calls before, or without, loading the
/// settings through [`crate::ConfigService`].
pub async fn publish_stored(
    db: &DatabaseConnection,
) -> Result<PrivateServerSettings, ConfigServiceError> {
    let seen = published_changes();
    let stored = settings::Entity::find_by_id(1)
        .one(db)
        .await?
        .map(|row| PrivateServerSettings::from_document(&row.data))
        .unwrap_or_default();
    stored.publish_read_since(seen);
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

    /// Two settings caches in one process: the read of the second began
    /// before the first published a change, and ends after it.
    #[test]
    fn an_older_read_does_not_undo_a_published_change() {
        let open = PrivateServerSettings::default();
        let private = with_address("203.0.113.7");
        let mut published = Published {
            changes: 4,
            setting: Some(open.clone()),
        };
        let second_read_began = published.changes;
        assert!(published.accept(&private, None));
        assert!(!published.accept(&open, Some(second_read_began)));
        assert_eq!(published.setting, Some(private.clone()));

        // Reading the same setting again is not a change, and a read that
        // began afterwards may bring a new one.
        let later_read_began = published.changes;
        assert!(!published.accept(&private, Some(later_read_began)));
        assert!(published.accept(&open, Some(later_read_began)));
    }

    #[test]
    fn a_change_keeps_what_it_does_not_name() {
        let stored = with_address("203.0.113.7");
        let address_only = PrivateServerChange {
            public_address: Some(Some("203.0.113.8".to_string())),
            ..Default::default()
        };
        assert_eq!(
            address_only.apply(&stored).unwrap(),
            with_address("203.0.113.8")
        );
        let public = PrivateServerChange {
            enabled: Some(false),
            ..Default::default()
        };
        let after = public.apply(&stored).unwrap();
        assert!(!after.enabled);
        assert_eq!(after.public_address, stored.public_address);
        let forget = PrivateServerChange {
            public_address: Some(None),
            ..Default::default()
        };
        assert_eq!(forget.apply(&stored).unwrap().public_address, None);
        // A stored address that does not pass does not block the switch.
        let private = PrivateServerChange {
            enabled: Some(true),
            ..Default::default()
        };
        assert!(private.apply(&with_address("127.0.0.1")).unwrap().enabled);
        assert!(PrivateServerChange {
            public_address: Some(Some("127.0.0.1".to_string())),
            ..Default::default()
        }
        .apply(&stored)
        .is_err());
    }
}
