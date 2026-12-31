// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who the server acts for when it works with no request behind it.
//!
//! Such work is stored and picked up later, so it keeps who asked for it and,
//! when they asked through an API key, which key. The identity it runs as is
//! derived again from both each time it is needed
//! ([`crate::ConversationService::authorization_for_unattended`]).

use std::net::IpAddr;

use temps_auth::context::AuthContext;

/// The API key some work was started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnattendedApiKey {
    pub id: i32,
    /// The address the key was used from, which its allowed networks are
    /// checked against. A key limited to some networks is refused without it.
    pub source: Option<IpAddr>,
}

/// A user, and the API key they acted through if they used one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnattendedPrincipal {
    pub user_id: i32,
    /// `None` for a signed-in user, who is held to their current role.
    pub api_key: Option<UnattendedApiKey>,
}

impl UnattendedPrincipal {
    /// The caller of a request.
    pub fn from_auth(auth: &AuthContext) -> Self {
        Self {
            user_id: auth.user_id(),
            api_key: auth.api_key_id().map(|id| UnattendedApiKey {
                id,
                source: auth.api_key_source(),
            }),
        }
    }

    /// The principal stored with some work. An address that does not parse
    /// counts as unknown.
    pub fn from_stored(
        user_id: i32,
        api_key_id: Option<i32>,
        api_key_source: Option<&str>,
    ) -> Self {
        Self {
            user_id,
            api_key: api_key_id.map(|id| UnattendedApiKey {
                id,
                source: api_key_source.and_then(|source| source.parse().ok()),
            }),
        }
    }

    pub fn api_key_id(&self) -> Option<i32> {
        self.api_key.map(|key| key.id)
    }

    /// The key's address as it is stored.
    pub fn api_key_source(&self) -> Option<String> {
        self.api_key
            .and_then(|key| key.source)
            .map(|source| source.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_principal_reads_back_as_it_was() {
        for source in ["203.0.113.7", "2001:db8::7"] {
            let principal = UnattendedPrincipal {
                user_id: 3,
                api_key: Some(UnattendedApiKey {
                    id: 9,
                    source: Some(source.parse().expect("address")),
                }),
            };
            assert_eq!(
                UnattendedPrincipal::from_stored(
                    3,
                    principal.api_key_id(),
                    principal.api_key_source().as_deref(),
                ),
                principal
            );
        }
        let user = UnattendedPrincipal::from_stored(3, None, None);
        assert_eq!((user.api_key_id(), user.api_key_source()), (None, None));
    }

    #[test]
    fn an_unreadable_address_keeps_the_key_and_drops_the_address() {
        let principal = UnattendedPrincipal::from_stored(3, Some(9), Some("somewhere"));
        assert_eq!(
            principal.api_key,
            Some(UnattendedApiKey {
                id: 9,
                source: None
            })
        );
    }
}
