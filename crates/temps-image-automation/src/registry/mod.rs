// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Read what a registry serves for a repository, without pulling it.
//!
//! [`ImageRegistry`] answers one question for the reconciler: which tag does
//! this policy select right now, and which digest does that tag resolve to.
//! [`HttpImageRegistry`] asks a registry over the distribution API
//! (ADR-140 D6); tests substitute their own implementation.

mod challenge;
mod http;
mod token_cache;

use std::fmt;

use async_trait::async_trait;
use thiserror::Error;

use crate::image_ref::ImageRepository;
use crate::policy::Policy;

pub use http::HttpImageRegistry;

/// A user name and password for a registry. `Debug` never prints the
/// password.
#[derive(Clone, PartialEq, Eq)]
pub struct RegistryCredentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for RegistryCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryCredentials")
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

/// How to reach one registry: who to authenticate as and which certificates
/// to trust. The default is anonymous with the system trust store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryAccess {
    pub credentials: Option<RegistryCredentials>,
    /// Skip certificate verification. Only ever set from the operator's own
    /// registry setting, for the host that setting names.
    pub accept_invalid_certs: bool,
    /// An additional PEM certificate authority to trust for this registry.
    pub ca_certificate_pem: Option<String>,
}

/// The tag a policy selected and the manifest digest it resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImage {
    pub tag: String,
    /// `sha256:…` (or `sha512:…`), validated.
    pub digest: String,
}

/// Why a registry could not be read. No variant carries text a registry
/// sent or a credential: the message is stored on the source and shown in
/// the console.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RegistryError {
    #[error("Registry host '{host}' is not an allowed destination: {reason}")]
    HostNotAllowed { host: String, reason: String },

    #[error("Could not {operation} at registry '{host}': {reason}")]
    Transport {
        host: String,
        operation: &'static str,
        reason: String,
    },

    #[error(
        "Registry '{host}' refused access to repository '{repository}'. If it is private, \
         configure the instance's Docker registry credentials for this host"
    )]
    Unauthorized { host: String, repository: String },

    #[error("Registry '{host}' has no '{reference}' in repository '{repository}'")]
    NotFound {
        host: String,
        repository: String,
        reference: String,
    },

    #[error("Registry '{host}' is rate limiting requests{}", .retry_after_seconds.map(|s| format!("; it asked to wait {s} seconds")).unwrap_or_default())]
    RateLimited {
        host: String,
        retry_after_seconds: Option<u64>,
    },

    #[error("Registry '{host}' answered HTTP {status} when asked to {operation}")]
    UnexpectedStatus {
        host: String,
        operation: &'static str,
        status: u16,
    },

    #[error(
        "Registry '{host}' sent an authentication challenge that cannot be answered: {reason}"
    )]
    InvalidChallenge { host: String, reason: String },

    #[error("Registry '{host}' sent more than {limit_bytes} bytes when asked to {operation}")]
    ResponseTooLarge {
        host: String,
        operation: &'static str,
        limit_bytes: usize,
    },

    #[error("Registry '{host}' sent an unusable response when asked to {operation}: {reason}")]
    InvalidResponse {
        host: String,
        operation: &'static str,
        reason: String,
    },

    #[error(
        "Repository '{repository}' at '{host}' has more than {limit} tags; follow a single tag \
         with the 'tag' policy instead"
    )]
    TooManyTags {
        host: String,
        repository: String,
        limit: usize,
    },
}

impl RegistryError {
    /// How long the registry asked every caller to stay away, if it did.
    pub fn rate_limited_for(&self) -> Option<Option<u64>> {
        match self {
            Self::RateLimited {
                retry_after_seconds,
                ..
            } => Some(*retry_after_seconds),
            Self::HostNotAllowed { .. }
            | Self::Transport { .. }
            | Self::Unauthorized { .. }
            | Self::NotFound { .. }
            | Self::UnexpectedStatus { .. }
            | Self::InvalidChallenge { .. }
            | Self::ResponseTooLarge { .. }
            | Self::InvalidResponse { .. }
            | Self::TooManyTags { .. } => None,
        }
    }
}

/// What a registry currently serves for a repository under a policy.
#[async_trait]
pub trait ImageRegistry: Send + Sync {
    /// The tag `policy` selects in `repository` and its digest. `Ok(None)`
    /// when the repository was read but no tag qualifies.
    async fn resolve(
        &self,
        repository: &ImageRepository,
        access: &RegistryAccess,
        policy: &Policy,
    ) -> Result<Option<ResolvedImage>, RegistryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_print_their_password() {
        let access = RegistryAccess {
            credentials: Some(RegistryCredentials {
                username: "robot".to_string(),
                password: "hunter2-secret".to_string(),
            }),
            ..Default::default()
        };
        let printed = format!("{access:?}");
        assert!(printed.contains("robot"), "{printed}");
        assert!(!printed.contains("hunter2-secret"), "{printed}");
    }

    #[test]
    fn only_a_rate_limit_asks_other_sources_to_wait() {
        let limited = RegistryError::RateLimited {
            host: "ghcr.io".to_string(),
            retry_after_seconds: Some(30),
        };
        assert_eq!(limited.rate_limited_for(), Some(Some(30)));
        assert!(limited.to_string().contains("wait 30 seconds"));

        let missing = RegistryError::NotFound {
            host: "ghcr.io".to_string(),
            repository: "org/app".to_string(),
            reference: "latest".to_string(),
        };
        assert_eq!(missing.rate_limited_for(), None);
    }
}
