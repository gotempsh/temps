// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The webhook a Git provider calls when a project's repository changes.
//!
//! A webhook lives at the provider and the project that uses it in the
//! database, so no single step can change both. The two are kept in
//! agreement by order, with a row of `git_webhook_registrations` for every
//! webhook that exists or may exist:
//!
//! 1. Before the project's transaction, the new webhook is recorded as
//!    `staged` and then created at the provider ([`changes`]). No provider is
//!    ever called with a transaction open.
//! 2. The transaction that saves the project makes the new webhook `active`
//!    and marks the ones it replaces `removing`, together with the project's
//!    own columns. It commits all of that or none.
//! 3. Once the outcome is known, the webhooks nobody uses are deleted at the
//!    provider ([`removal`]): the replaced ones after a commit, the staged one
//!    after a failure. A deletion that fails stays recorded and is retried in
//!    the background; administrators are told when it keeps failing.
//!
//! A process that stops between two steps leaves a `staged` or `removing` row
//! behind, which the background worker finishes.

use super::*;
use temps_core::notifications::NotificationService;

mod changes;
#[cfg(test)]
mod lifecycle_tests;
mod providers;
mod registrations;
mod reinstall;
mod removal;

pub(super) use changes::{RepositoryTarget, WebhookChange};
pub(super) use registrations::Registration;

/// Resolve the git webhook delivery base from the settings row:
/// `public_ingress_url` when set, `external_url` otherwise, and the local
/// development address when neither is configured.
fn git_webhook_base_url(settings: Option<&temps_config::AppSettings>) -> String {
    settings
        .and_then(temps_config::AppSettings::configured_public_ingress_url)
        .unwrap_or_else(|| "http://localhost:8080".to_string())
}

/// Registers and removes the repository webhooks of projects.
pub(crate) struct RepositoryWebhooks {
    db: Arc<temps_database::DbConnection>,
    config_service: Arc<temps_config::ConfigService>,
    git_provider_manager: Arc<temps_git::GitProviderManager>,
    encryption_service: Arc<temps_core::EncryptionService>,
    /// Late-bound: the plugin that provides it may register after this one.
    notifications: std::sync::OnceLock<Arc<dyn NotificationService>>,
}

impl RepositoryWebhooks {
    pub(super) fn new(
        db: Arc<temps_database::DbConnection>,
        config_service: Arc<temps_config::ConfigService>,
        git_provider_manager: Arc<temps_git::GitProviderManager>,
        encryption_service: Arc<temps_core::EncryptionService>,
    ) -> Self {
        Self {
            db,
            config_service,
            git_provider_manager,
            encryption_service,
            notifications: std::sync::OnceLock::new(),
        }
    }

    /// Base URL a git provider is told to deliver webhooks to, with no
    /// trailing slash.
    ///
    /// The provider calls from its own infrastructure, so this is the public
    /// ingress URL (ADR-051) and not necessarily where operators reach the
    /// console. An unreadable settings row falls back like an unconfigured
    /// one: a failed read must not abort a project's git setup.
    async fn git_webhook_base_url(&self) -> String {
        let settings = self.config_service.get_settings().await.ok();
        git_webhook_base_url(settings.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ADR-051 D2: provider webhooks are delivered to the public ingress URL.
    #[test]
    fn git_webhooks_are_delivered_to_the_public_ingress_url_when_set() {
        let settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            public_ingress_url: Some("https://hooks.example.com/".to_string()),
            ..Default::default()
        };
        assert_eq!(
            git_webhook_base_url(Some(&settings)),
            "https://hooks.example.com"
        );
    }

    #[test]
    fn git_webhooks_fall_back_to_the_external_url_then_the_local_default() {
        let settings = temps_config::AppSettings {
            external_url: Some("https://console.example.com".to_string()),
            ..Default::default()
        };
        assert_eq!(
            git_webhook_base_url(Some(&settings)),
            "https://console.example.com"
        );
        assert_eq!(
            git_webhook_base_url(Some(&temps_config::AppSettings::default())),
            "http://localhost:8080"
        );
        // An unreadable settings row behaves like an unconfigured one.
        assert_eq!(git_webhook_base_url(None), "http://localhost:8080");
    }
}
