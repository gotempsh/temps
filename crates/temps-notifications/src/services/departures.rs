// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Telling the destinations a change took away: a notification provider
//! changed or deleted, or a destination no longer approved for security
//! notifications. A snapshot of who receives them before the change, the
//! comparison after it (by the fields that decide where messages go, and by
//! mailbox for recipient lists), and the notices sent with each provider's
//! previous configuration, administrators included when the change left no
//! email provider reaching them.

use super::security_delivery::{
    Administrators, LAST_CLOUD_NOTICE_TIMEOUT, SECURITY_DESTINATION_TIMEOUT,
    SECURITY_SEND_CONCURRENCY,
};
use super::*;
use crate::security_events::destinations::DeliveryOutcome;

mod target;
#[cfg(test)]
mod target_tests;

/// The configuration fields that decide where a provider's messages go, by
/// provider type, for a configuration [`target::delivery_target`] cannot
/// read. Credentials, sender names and transport options are left out:
/// changing them does not move the destination. A type not listed here is
/// compared on its whole configuration.
fn destination_keys(provider_type: &str) -> Option<&'static [&'static str]> {
    match provider_type {
        "email" => Some(&["smtp_host", "smtp_port"]),
        "cloudflare" => Some(&["account_id"]),
        // The webhook decides the channel; the stored `channel` is not sent.
        "slack" => Some(&["webhook_url"]),
        "webhook" => Some(&["url"]),
        TELEGRAM_PROVIDER_TYPE => Some(&["chat_id", "message_thread_id"]),
        _ => None,
    }
}

/// Whether a provider type lists its recipients in `to_addresses`.
fn has_recipient_list(provider_type: &str) -> bool {
    matches!(provider_type, "email" | "cloudflare")
}

/// The mailbox a recipient value delivers to, for comparing two values:
/// its address without a display name, lowercased (`Ops <ops@example.test>`
/// and `ops@example.test` are the same mailbox).
pub(super) fn mailbox_address(value: &str) -> String {
    match value.parse::<Mailbox>() {
        Ok(mailbox) => mailbox.email.to_string().to_ascii_lowercase(),
        Err(_) => value.trim().to_ascii_lowercase(),
    }
}

/// The mailboxes in `config`'s `to_addresses`; see [`mailbox_address`].
fn recipients(config: &serde_json::Value) -> Vec<String> {
    config
        .get("to_addresses")
        .and_then(serde_json::Value::as_array)
        .map(|addresses| {
            addresses
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(mailbox_address)
                .collect()
        })
        .unwrap_or_default()
}

/// Which part of a provider a change took away, as the configuration to tell
/// it with: `before` itself when the provider is no longer reached
/// (`after` is `None`) or now goes somewhere else; `before` narrowed to the
/// removed recipients when only some recipients were removed from a list;
/// `None` when every destination it had is still reached.
fn departed_destination(
    provider_type: &str,
    before: &serde_json::Value,
    after: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let Some(after) = after else {
        return Some(before.clone());
    };
    let same_place = match (
        target::delivery_target(provider_type, before),
        target::delivery_target(provider_type, after),
    ) {
        (Some(before), Some(after)) => before == after,
        // Not read as its sender reads it: compare what is stored.
        _ => match destination_keys(provider_type) {
            Some(keys) => keys.iter().all(|key| before.get(key) == after.get(key)),
            None => before == after,
        },
    };
    if !same_place {
        return Some(before.clone());
    }
    if !has_recipient_list(provider_type) {
        return None;
    }
    let kept = recipients(after);
    let removed: Vec<serde_json::Value> = before
        .get("to_addresses")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|address| {
            address
                .as_str()
                .is_some_and(|address| !kept.contains(&mailbox_address(address)))
        })
        .cloned()
        .collect();
    if removed.is_empty() {
        return None;
    }
    let mut narrowed = before.clone();
    narrowed["to_addresses"] = serde_json::Value::Array(removed);
    Some(narrowed)
}

/// The destinations security notifications reached at one moment, with the configuration each had; see
/// [`NotificationService::snapshot_destinations`]. Short-lived: it holds
/// each provider's decrypted configuration only to compare it with the one
/// stored after the change, and its `Debug` shows provider IDs alone.
pub struct DestinationSnapshot {
    providers: Vec<(notification_providers::Model, Option<serde_json::Value>)>,
    temps_cloud: bool,
}

impl std::fmt::Debug for DestinationSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DestinationSnapshot")
            .field("temps_cloud", &self.temps_cloud)
            .field(
                "provider_ids",
                &self
                    .providers
                    .iter()
                    .map(|(provider, _)| provider.id)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl DestinationSnapshot {
    /// The providers it holds.
    pub fn provider_ids(&self) -> Vec<i32> {
        self.providers
            .iter()
            .map(|(provider, _)| provider.id)
            .collect()
    }
}

/// The destinations a change took away; see
/// [`NotificationService::departed_since`]. Holds their configuration as it
/// was, decrypted, only until [`NotificationService::tell_departed`] sends;
/// its `Debug` shows provider IDs alone.
pub struct Departures {
    destinations: Vec<DepartedDestination>,
    /// No email provider reaches the administrators any more.
    tell_administrators: bool,
    /// Temps Cloud no longer receives security notifications.
    temps_cloud: bool,
}

struct DepartedDestination {
    provider: notification_providers::Model,
    /// The configuration to tell it with.
    config: serde_json::Value,
    /// No longer reached at all, as opposed to reached somewhere else.
    gone: bool,
    /// Held while something is sent through it: an email provider's notice to
    /// its own recipients and the one to the administrators would otherwise
    /// open more connections together than some mail services accept.
    sending: tokio::sync::Mutex<()>,
}

impl Departures {
    /// Whether the change took no destination away.
    pub fn is_empty(&self) -> bool {
        self.destinations.is_empty() && !self.temps_cloud
    }

    /// The providers it would tell.
    pub fn provider_ids(&self) -> Vec<i32> {
        self.destinations
            .iter()
            .map(|destination| destination.provider.id)
            .collect()
    }
}

impl std::fmt::Debug for Departures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Departures")
            .field("provider_ids", &self.provider_ids())
            .field("tell_administrators", &self.tell_administrators)
            .field("temps_cloud", &self.temps_cloud)
            .finish()
    }
}

impl NotificationService {
    /// The destinations security notifications reach now, each provider with
    /// the configuration it is stored with: taken before a provider or the
    /// approved destinations change, so [`Self::departed_since`] can tell the
    /// destinations the change takes away.
    pub async fn snapshot_destinations(
        &self,
    ) -> std::result::Result<DestinationSnapshot, sea_orm::DbErr> {
        let approved = self.approved_destinations().await?;
        let providers = approved
            .providers
            .into_iter()
            .map(|provider| {
                let config = self.stored_config(&provider);
                (provider, config)
            })
            .collect();
        Ok(DestinationSnapshot {
            providers,
            temps_cloud: approved.temps_cloud,
        })
    }

    /// Serialize the changes that decide who receives security notifications
    /// (a provider changed or deleted, a destination approved or removed): hold the guard
    /// from [`Self::snapshot_destinations`] until [`Self::departed_since`],
    /// so a concurrent change cannot slip between them and be reported as
    /// this one. Temps runs one control plane per instance, so a lock in
    /// this process covers every change.
    /// The guard is owned, so a background task can carry it through the
    /// comparison.
    pub async fn lock_channel_changes(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.channel_changes.clone().lock_owned().await
    }

    /// The destinations of `before` that a change since took away: a
    /// provider no longer reached (deleted, disabled, or no longer approved
    /// for security notifications), or reached somewhere
    /// else (see [`departed_destination`]: a new URL, chat or mail server,
    /// or recipients removed from its list). Each keeps the configuration it
    /// had when the snapshot was taken, narrowed to the removed recipients
    /// when only some were. A destination still reached as before is left
    /// out, whatever else changed (a rotated password or token, a new sender
    /// name): the change's own notification reaches it.
    ///
    /// Call it right after the change, under the same
    /// [`Self::lock_channel_changes`] guard as the snapshot, and hand the
    /// result to [`Self::tell_departed`].
    pub async fn departed_since(
        &self,
        before: DestinationSnapshot,
    ) -> std::result::Result<Departures, sea_orm::DbErr> {
        let approved = self.approved_destinations().await?;
        let reached = approved.providers;
        // Every email provider also writes to the administrators, so they
        // lose nothing while one is still reached.
        let email_still_reached = reached
            .iter()
            .any(|provider| provider.provider_type == "email");
        let now: std::collections::HashMap<i32, Option<serde_json::Value>> = reached
            .into_iter()
            .map(|provider| (provider.id, self.stored_config(&provider)))
            .collect();
        let mut destinations = Vec::new();
        for (provider, config) in before.providers {
            let Some(config) = config else {
                warn!(
                    provider_id = provider.id,
                    provider_type = %provider.provider_type,
                    "a notification destination's configuration could not be read before a channel change; it cannot be told"
                );
                continue;
            };
            let gone = !now.contains_key(&provider.id);
            let current = now.get(&provider.id).and_then(Option::as_ref);
            if let Some(config) = departed_destination(&provider.provider_type, &config, current) {
                destinations.push(DepartedDestination {
                    provider,
                    config,
                    gone,
                    sending: tokio::sync::Mutex::new(()),
                });
            }
        }
        Ok(Departures {
            destinations,
            tell_administrators: !email_still_reached,
            temps_cloud: before.temps_cloud && !approved.temps_cloud,
        })
    }

    /// Right after a change to who receives security notifications
    /// (`operation`) succeeded, before anything else is awaited: work out,
    /// still holding its lock, which destinations it took away and send them
    /// `notice` (see [`Self::tell_departed`] for when the lock is
    /// released). On a task of its own, which owns all of
    /// it, so the request does not wait for it and a client that disconnects
    /// cannot drop the notice.
    pub fn tell_departed_in_background(
        self: &Arc<Self>,
        channel_change: tokio::sync::OwnedMutexGuard<()>,
        before: DestinationSnapshot,
        notice: Notification,
        operation: &'static str,
    ) {
        let service = self.clone();
        tokio::spawn(async move {
            let departures = match service.departed_since(before).await {
                Ok(departures) if departures.is_empty() => return,
                Ok(departures) => departures,
                Err(error) => {
                    warn!(
                        operation,
                        error = %error,
                        "could not work out which destinations no longer receive security notifications; they were not told"
                    );
                    return;
                }
            };
            // Each destination and each carrier of the administrators' notice
            // has its own time limit, so this ends.
            let told = service
                .tell_departed(departures, &notice, channel_change)
                .await;
            if told > 0 {
                info!(
                    operation,
                    told, "told destinations a channel change took away"
                );
            }
        });
    }

    /// Send `notification` to every destination in `departures`, a few at a
    /// time and each within its own time limit, so a slow or dead one holds
    /// up only itself; each is sent with the configuration it had before
    /// the change. An email provider writes
    /// only to the recipients taken away. When the change left no email
    /// provider reaching the administrators, they are told too, through an
    /// email provider the change removed, each once (an administrator a
    /// removed provider also lists is told as an administrator, not by that
    /// provider's own notice). Failures are logged per
    /// destination. Returns how many destinations accepted it.
    ///
    /// `channel_change` is the change's [`Self::lock_channel_changes`]
    /// guard. It is released at once, or, when Temps Cloud was taken away,
    /// once Cloud's notice was attempted: Cloud is reached through the link
    /// as it is now, so a change that switches it off waits for that notice
    /// (see `CloudSecurityDestination::tell_before_leaving`).
    pub async fn tell_departed(
        &self,
        departures: Departures,
        notification: &Notification,
        channel_change: tokio::sync::OwnedMutexGuard<()>,
    ) -> usize {
        self.tell_departed_within(
            departures,
            notification,
            channel_change,
            SECURITY_DESTINATION_TIMEOUT,
        )
        .await
    }

    /// [`Self::tell_departed`] with the time limit of a security
    /// notification: `within` for each destination once its turn comes, and
    /// for each message of an email provider.
    async fn tell_departed_within(
        &self,
        departures: Departures,
        notification: &Notification,
        channel_change: tokio::sync::OwnedMutexGuard<()>,
        within: std::time::Duration,
    ) -> usize {
        let Departures {
            destinations,
            tell_administrators,
            temps_cloud,
        } = departures;
        let until_cloud_is_told = temps_cloud.then_some(channel_change);
        let carriers: Vec<&DepartedDestination> = if tell_administrators {
            destinations
                .iter()
                .filter(|destination| {
                    destination.gone && destination.provider.provider_type == "email"
                })
                .collect()
        } else {
            Vec::new()
        };
        // Every email provider also writes to the administrators. While one
        // is still reached they lose nothing; otherwise the administrators'
        // notice tells them, retrying each on the next carrier. Either way a
        // removed provider leaves them out of its own notice.
        let administrators = if destinations
            .iter()
            .any(|destination| destination.provider.provider_type == "email")
        {
            security_delivery::administrator_addresses(self.db.as_ref())
                .await
                .unwrap_or_else(|error| {
                    warn!(
                        error = %error,
                        "could not read the administrators; only listed recipients are told that a destination was taken away"
                    );
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        let administrator_mailboxes: std::collections::HashSet<String> = administrators
            .iter()
            .map(|address| mailbox_address(address))
            .collect();
        let to_tell = if carriers.is_empty() {
            Vec::new()
        } else {
            administrators
        };
        let sending = tokio::sync::Semaphore::new(SECURITY_SEND_CONCURRENCY);
        // The administrators' notice comes first here, and so has the first
        // carrier before that carrier's own recipients do.
        let (carried, told, cloud_told) = futures::future::join3(
            self.tell_administrators_departed(&carriers, to_tell, notification, within),
            futures::future::join_all(destinations.iter().map(|destination| async {
                let _sending = destination.sending.lock().await;
                let Ok(_permit) = sending.acquire().await else {
                    return false;
                };
                self.tell_one_departed(destination, &administrator_mailboxes, notification, within)
                    .await
            })),
            async {
                let Some(_channel_change) = until_cloud_is_told else {
                    return false;
                };
                self.tell_temps_cloud_departed(notification, within.min(LAST_CLOUD_NOTICE_TIMEOUT))
                    .await
            },
        )
        .await;
        let mut accepted: std::collections::HashSet<i32> = destinations
            .iter()
            .zip(&told)
            .filter(|(_, told)| **told)
            .map(|(destination, _)| destination.provider.id)
            .collect();
        accepted.extend(carried);
        accepted.len() + usize::from(cloud_told)
    }

    /// Tell Temps Cloud, which still delivers other notifications, that it no
    /// longer receives the security ones. `false` when it was not told.
    pub(super) async fn tell_temps_cloud_departed(
        &self,
        notification: &Notification,
        within: std::time::Duration,
    ) -> bool {
        let Some(cloud) = self.temps_cloud_provider() else {
            return false;
        };
        match Self::send_to_temps_cloud(&cloud, notification, within).await {
            Ok(DeliveryOutcome::Accepted) => true,
            Ok(_) => {
                warn!(
                    timeout_secs = within.as_secs(),
                    "telling Temps Cloud that a change took it away timed out"
                );
                false
            }
            Err(error) => {
                warn!(error = %error, "could not tell Temps Cloud that a change took it away");
                false
            }
        }
    }

    /// Tell one departed destination; an email provider leaves out the
    /// mailboxes in `told_as_administrators`. `false` when it was not told:
    /// it failed or did not answer `within` that time (logged), or an email
    /// provider listed nobody else.
    async fn tell_one_departed(
        &self,
        destination: &DepartedDestination,
        told_as_administrators: &std::collections::HashSet<String>,
        notification: &Notification,
        within: std::time::Duration,
    ) -> bool {
        let provider = &destination.provider;
        let sent = self
            .send_through_provider(
                provider,
                &destination.config,
                Administrators::LeftOut(told_as_administrators),
                notification,
                within,
            )
            .await;
        match sent {
            Ok(DeliveryOutcome::NoRecipient) => false,
            Ok(DeliveryOutcome::Accepted | DeliveryOutcome::Partly) => {
                info!(
                    provider_id = provider.id,
                    provider_type = %provider.provider_type,
                    "told a notification destination that a change took it away"
                );
                true
            }
            Ok(
                DeliveryOutcome::TimedOut
                | DeliveryOutcome::TryAgain { .. }
                | DeliveryOutcome::GaveUp
                | DeliveryOutcome::StillTrying,
            ) => {
                warn!(
                    provider_id = provider.id,
                    provider_type = %provider.provider_type,
                    timeout_secs = within.as_secs(),
                    "a notification destination did not accept in time that a change took it away"
                );
                false
            }
            Err(error) => {
                warn!(
                    provider_id = provider.id,
                    provider_type = %provider.provider_type,
                    error = %error,
                    "could not tell a notification destination that a change took it away"
                );
                false
            }
        }
    }

    /// Tell each of `administrators` once, through the first of `carriers`
    /// (email providers the change removed) that accepts a message to them:
    /// an administrator one server refuses twice, or does not answer for in
    /// time, is tried on the next.
    /// Returns the carriers that told at least one.
    async fn tell_administrators_departed(
        &self,
        carriers: &[&DepartedDestination],
        administrators: Vec<String>,
        notification: &Notification,
        within: std::time::Duration,
    ) -> std::collections::HashSet<i32> {
        let mut remaining = administrators;
        let mut accepted_by = std::collections::HashSet::new();
        for carrier in carriers {
            if remaining.is_empty() {
                break;
            }
            let email = match self
                .email_from_config(carrier.provider.id, &carrier.config)
                .await
            {
                Ok(email) => email,
                Err(error) => {
                    warn!(
                        provider_id = carrier.provider.id,
                        error = %error,
                        "could not prepare an email provider to tell the administrators of a channel change"
                    );
                    continue;
                }
            };
            let _sending = carrier.sending.lock().await;
            let told =
                security_delivery::mail_each(&email, remaining.clone(), within, notification)
                    .await
                    .accepted;
            if !told.is_empty() {
                accepted_by.insert(carrier.provider.id);
            }
            remaining.retain(|administrator| !told.contains(administrator));
        }
        if !remaining.is_empty() {
            warn!(
                administrators = remaining.len(),
                "some administrators could not be told that a channel change took away their last email destination"
            );
        }
        accepted_by
    }

    /// An email provider configured as `config`, ready to send.
    pub(super) async fn email_from_config(
        &self,
        provider_id: i32,
        config: &serde_json::Value,
    ) -> Result<EmailProvider> {
        let mut email: EmailProvider = serde_json::from_value(config.clone()).map_err(|error| {
            NotificationError::ConfigParse {
                provider_id: Some(provider_id),
                reason: config_parse_reason(&error),
            }
        })?;
        email.initialize(self.db.clone()).await?;
        Ok(email)
    }

    /// A provider's configuration as stored, for comparing two versions of
    /// it: `None` when it cannot be read, which never compares equal.
    pub(super) fn stored_config(
        &self,
        provider: &notification_providers::Model,
    ) -> Option<serde_json::Value> {
        self.encryption_service
            .decrypt_string(&provider.config)
            .ok()
            .and_then(|config| serde_json::from_str(&config).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::tests::{
        refused_smtp_port, service_with_managed_sender, smtp_test_provider,
        start_recording_smtp_server, start_smtp_server_allowing, user_with_email,
    };
    use sea_orm::MockDatabase;
    use temps_core::security_events::CloudSecurityDestination;
    use temps_test_utils::TestDatabase;

    /// An email provider row sending through the fake server at `port` to
    /// `recipient`, stored encrypted as the service stores it.
    async fn store_email_provider(
        service: &NotificationService,
        db: &DatabaseConnection,
        name: &str,
        port: u16,
        recipient: &str,
    ) -> notification_providers::Model {
        let now = Utc::now();
        notification_providers::ActiveModel {
            name: Set(name.to_string()),
            provider_type: Set("email".to_string()),
            config: Set(stored_email_config(service, port, recipient)),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    fn stored_email_config(service: &NotificationService, port: u16, recipient: &str) -> String {
        stored_email_config_from(service, port, recipient, None)
    }

    fn stored_email_config_from(
        service: &NotificationService,
        port: u16,
        recipient: &str,
        from_name: Option<&str>,
    ) -> String {
        let config = serde_json::json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "username": null,
            "password": null,
            "from_address": "temps@example.com",
            "from_name": from_name,
            "to_addresses": [recipient],
            "tls_mode": "None",
            "starttls_required": false,
            "accept_invalid_certs": false,
        });
        service
            .encryption_service
            .encrypt_string(&config.to_string())
            .unwrap()
    }

    fn email_destination(password: &str, from_name: &str, to: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "smtp_host": "smtp.example.test",
            "smtp_port": 587,
            "username": "alerts",
            "password": password,
            "from_address": "temps@example.test",
            "from_name": from_name,
            "to_addresses": to,
            "tls_mode": "Starttls",
        })
    }

    /// Editing what does not decide where messages go (a rotated password,
    /// a new sender name, another bot token) takes nothing away: the change's
    /// own notification still reaches those destinations.
    #[test]
    fn an_edit_that_keeps_the_destination_takes_nothing_away() {
        let before = email_destination("old-secret", "Temps", &["ops@example.test"]);
        let rotated = email_destination("new-secret", "Temps alerts", &["OPS@example.test"]);
        assert_eq!(departed_destination("email", &before, Some(&rotated)), None);

        let telegram = serde_json::json!({"bot_token": "1:old", "chat_id": "-100"});
        let new_bot = serde_json::json!({"bot_token": "2:new", "chat_id": "-100"});
        assert_eq!(
            departed_destination(TELEGRAM_PROVIDER_TYPE, &telegram, Some(&new_bot)),
            None
        );

        let webhook =
            serde_json::json!({"url": "https://hooks.example.test/a", "headers": {"x": "1"}});
        let new_header =
            serde_json::json!({"url": "https://hooks.example.test/a", "headers": {"x": "2"}});
        assert_eq!(
            departed_destination("webhook", &webhook, Some(&new_header)),
            None
        );

        // The Slack webhook decides the channel; the stored one is not sent.
        let slack =
            serde_json::json!({"webhook_url": "https://hooks.example.test/s", "channel": "#ops"});
        let renamed =
            serde_json::json!({"webhook_url": "https://hooks.example.test/s", "channel": "#all"});
        assert_eq!(departed_destination("slack", &slack, Some(&renamed)), None);

        // A new display name on the same mailbox removes nobody.
        let named = email_destination("old-secret", "Temps", &["Ops <ops@example.test>"]);
        let renamed = email_destination("old-secret", "Temps", &["Team <OPS@example.test>"]);
        assert_eq!(departed_destination("email", &named, Some(&renamed)), None);
        assert_eq!(departed_destination("email", &before, Some(&renamed)), None);

        // Adding a recipient removes nobody.
        let added = email_destination(
            "old-secret",
            "Temps",
            &["ops@example.test", "new@example.test"],
        );
        assert_eq!(departed_destination("email", &before, Some(&added)), None);
    }

    /// A destination that is gone, or now somewhere else, is told with what
    /// it had; when only some recipients were removed, only they are told.
    #[test]
    fn a_destination_moved_or_removed_is_told_with_what_it_had() {
        let before = email_destination("s", "Temps", &["ops@example.test", "lead@example.test"]);
        assert_eq!(
            departed_destination("email", &before, None),
            Some(before.clone())
        );

        let mut new_server = before.clone();
        new_server["smtp_host"] = serde_json::json!("mail.elsewhere.test");
        assert_eq!(
            departed_destination("email", &before, Some(&new_server)),
            Some(before.clone())
        );

        let fewer = email_destination("s", "Temps", &["ops@example.test", "new@example.test"]);
        let told = departed_destination("email", &before, Some(&fewer)).unwrap();
        assert_eq!(
            told["to_addresses"],
            serde_json::json!(["lead@example.test"])
        );
        assert_eq!(told["smtp_host"], before["smtp_host"]);

        let slack =
            serde_json::json!({"webhook_url": "https://hooks.example.test/s", "channel": "#ops"});
        let other_hook =
            serde_json::json!({"webhook_url": "https://hooks.example.test/t", "channel": "#ops"});
        assert_eq!(
            departed_destination("slack", &slack, Some(&other_hook)),
            Some(slack.clone())
        );

        // A type without known destination fields: any change counts.
        let unknown = serde_json::json!({"a": 1});
        assert_eq!(
            departed_destination("pager", &unknown, Some(&serde_json::json!({"a": 2}))),
            Some(unknown.clone())
        );
        assert_eq!(
            departed_destination("pager", &unknown, Some(&unknown)),
            None
        );
    }

    /// A notice for removed recipients goes to them alone: not to the
    /// provider's other recipients, and not to the administrators every
    /// ordinary email notification also reaches (which would need the
    /// database this provider's mock refuses).
    #[tokio::test]
    async fn an_email_sent_only_to_some_recipients_reaches_only_them() {
        let (port, delivered) = start_recording_smtp_server().await;
        let provider = smtp_test_provider(port, &["kept@example.test", "gone@example.test"]).await;

        provider
            .send_only_to(
                &Notification::new("Notification channel changed or removed", "Notice"),
                vec!["gone@example.test".to_string()],
            )
            .await
            .unwrap();

        assert_eq!(*delivered.lock().unwrap(), vec!["gone@example.test"]);
    }

    /// A departed email provider as [`NotificationService::departed_since`]
    /// returns it: SMTP on `port` of this machine, telling `to`.
    fn departed_email(id: i32, port: u16, to: &[&str]) -> DepartedDestination {
        let now = Utc::now();
        DepartedDestination {
            provider: notification_providers::Model {
                id,
                name: format!("Removed {id}"),
                provider_type: "email".to_string(),
                config: String::new(),
                enabled: true,
                created_at: now,
                updated_at: now,
            },
            config: serde_json::json!({
                "smtp_host": "127.0.0.1",
                "smtp_port": port,
                "username": null,
                "password": null,
                "from_address": "temps@example.test",
                "from_name": null,
                "to_addresses": to,
                "tls_mode": "None",
                "starttls_required": false,
                "accept_invalid_certs": false,
            }),
            gone: true,
            sending: tokio::sync::Mutex::new(()),
        }
    }

    /// A service whose database has one administrator, `lead@example.test`,
    /// and answers nothing else.
    fn service_with_one_administrator() -> NotificationService {
        service_with_administrators(&["lead@example.test"])
    }

    fn service_with_administrators(emails: &[&str]) -> NotificationService {
        let administrators: Vec<_> = emails.iter().map(|email| user_with_email(email)).collect();
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([administrators]);
        NotificationService::new(
            Arc::new(db.into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "departed-listed-administrator-test",
            )),
        )
    }

    /// Temps Cloud whose sends wait until they are let through.
    struct HeldCloud {
        sending: tokio::sync::Notify,
        let_through: tokio::sync::Notify,
        accepted: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ManagedNotificationSender for HeldCloud {
        fn notifications_enabled(&self) -> bool {
            true
        }

        fn notifications_available(&self) -> bool {
            true
        }

        fn pseudonymize_notification_id(
            &self,
            notification_id: &str,
        ) -> std::result::Result<String, CloudNotificationError> {
            Ok(notification_id.to_string())
        }

        async fn send_managed_notification(
            &self,
            _request: &ManagedNotificationRequest,
        ) -> std::result::Result<(), CloudNotificationError> {
            self.sending.notify_one();
            self.let_through.notified().await;
            self.accepted
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn send_managed_notification_once(
            &self,
            _notification_id: &str,
            request: &ManagedNotificationRequest,
        ) -> std::result::Result<(), CloudNotificationError> {
            self.send_managed_notification(request).await
        }
    }

    /// Temps Cloud loses its approval while another administrator switches
    /// its notifications off. The switch waits until the approval's last
    /// notice was attempted, as nothing can be sent there afterwards, and
    /// then has nothing of its own to tell.
    #[tokio::test]
    async fn switching_cloud_off_waits_for_the_notice_of_its_removed_approval() {
        let cloud = Arc::new(HeldCloud {
            sending: tokio::sync::Notify::new(),
            let_through: tokio::sync::Notify::new(),
            accepted: std::sync::atomic::AtomicUsize::new(0),
        });
        let no_approvals = || {
            Vec::<(
                temps_entities::security_notification_destinations::Model,
                Option<notification_providers::Model>,
            )>::new()
        };
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([no_approvals(), no_approvals()]);
        let service = Arc::new(service_with_managed_sender(
            Arc::new(db.into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "departed-cloud-test",
            )),
            cloud.clone(),
        ));
        service.tell_departed_in_background(
            service.lock_channel_changes().await,
            DestinationSnapshot {
                providers: Vec::new(),
                temps_cloud: true,
            },
            Notification::new("Notification channel changed or removed", "Notice"),
            "SECURITY_NOTIFICATION_SETTINGS_UPDATED",
        );
        let limit = std::time::Duration::from_secs(5);
        tokio::time::timeout(limit, cloud.sending.notified())
            .await
            .expect("Temps Cloud is told that its approval was removed");

        let leaving = service.tell_before_leaving(
            temps_core::security_events::CLOUD_FEATURES_OPERATION,
            "Ada",
            None,
        );
        tokio::pin!(leaving);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut leaving)
                .await
                .is_err(),
            "Temps Cloud was switched off before its last notice was sent"
        );

        cloud.let_through.notify_one();
        tokio::time::timeout(limit, leaving)
            .await
            .expect("the switch goes on once the notice was attempted");
        assert_eq!(cloud.accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// An administrator a removed email provider also lists is told once,
    /// as an administrator; the provider's other recipients are told by its
    /// own notice.
    #[tokio::test]
    async fn a_listed_administrator_is_told_once() {
        let service = service_with_one_administrator();
        let (port, delivered) = start_recording_smtp_server().await;
        let departures = Departures {
            destinations: vec![departed_email(
                1,
                port,
                &["Lead <LEAD@example.test>", "ops@example.test"],
            )],
            tell_administrators: true,
            temps_cloud: false,
        };
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let told = service
            .tell_departed(departures, &notice, service.lock_channel_changes().await)
            .await;

        assert_eq!(told, 1);
        let mut recipients = delivered.lock().unwrap().clone();
        recipients.sort();
        assert_eq!(recipients, vec!["lead@example.test", "ops@example.test"]);
    }

    /// An administrator a removed provider lists, whose server cannot reach
    /// them, is still told through another removed provider.
    #[tokio::test]
    async fn a_listed_administrator_whose_provider_fails_is_told_through_another() {
        let service = service_with_one_administrator();
        let (port, delivered) = start_recording_smtp_server().await;
        let departures = Departures {
            destinations: vec![
                departed_email(1, refused_smtp_port().await, &["Lead <lead@example.test>"]),
                departed_email(2, port, &[]),
            ],
            tell_administrators: true,
            temps_cloud: false,
        };
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let told = service
            .tell_departed(departures, &notice, service.lock_channel_changes().await)
            .await;

        // Neither accepted a notice of its own (the first is down, the second
        // lists nobody but the administrators); the second carried theirs.
        assert_eq!(told, 1);
        assert_eq!(*delivered.lock().unwrap(), vec!["lead@example.test"]);
    }

    /// The last email provider is removed, and its server limits the
    /// connections of one account, as Exchange Online does at three: there is
    /// no other to tell anyone through, so everybody is told through it, once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_limits_connections_still_tells_everybody_it_is_removed() {
        for allowed in [3, 2, 1] {
            let administrators: Vec<String> =
                (1..=5).map(|n| format!("admin{n}@example.test")).collect();
            let listed: Vec<String> = (1..=5).map(|n| format!("ops{n}@example.test")).collect();
            fn borrowed(emails: &[String]) -> Vec<&str> {
                emails.iter().map(String::as_str).collect()
            }
            let service = service_with_administrators(&borrowed(&administrators));
            let (port, delivered) = start_smtp_server_allowing(allowed).await;
            let departures = Departures {
                destinations: vec![departed_email(1, port, &borrowed(&listed))],
                tell_administrators: true,
                temps_cloud: false,
            };
            let notice = Notification::new("Notification channel changed or removed", "Notice");

            assert_eq!(
                service
                    .tell_departed(departures, &notice, service.lock_channel_changes().await)
                    .await,
                1
            );

            let mut told = delivered.lock().unwrap().clone();
            told.sort();
            assert_eq!(
                told,
                [administrators, listed].concat(),
                "{allowed} connections allowed"
            );
        }
    }

    /// A removed Cloudflare provider writes one message per recipient too, so
    /// one it never gets an answer for does not cost the others theirs.
    #[tokio::test]
    async fn a_removed_cloudflare_provider_tells_the_recipients_it_can_reach() {
        use wiremock::matchers::body_partial_json;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (recipient, delay) in [("stall", 60), ("zoe", 0)] {
            Mock::given(body_partial_json(
                serde_json::json!({"to": format!("{recipient}@example.test")}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(delay)),
            )
            .expect(1)
            .mount(&server)
            .await;
        }
        let mut removed = departed_email(1, 1, &[]);
        removed.provider.provider_type = "cloudflare".to_string();
        removed.config = serde_json::json!({
            "account_id": "account",
            "api_token": "token",
            "from_address": "temps@example.test",
            "to_addresses": ["stall@example.test", "zoe@example.test"],
            "api_base": server.uri(),
        });
        let departures = Departures {
            destinations: vec![removed],
            tell_administrators: true,
            temps_cloud: false,
        };
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let service = service_with_one_administrator();
        let told = service
            .tell_departed_within(
                departures,
                &notice,
                service.lock_channel_changes().await,
                std::time::Duration::from_secs(5),
            )
            .await;

        assert_eq!(told, 1);
    }

    /// An administrator the first removed email provider cannot deliver to
    /// is told through the next one; each administrator is told once.
    #[tokio::test]
    async fn an_administrator_one_removed_provider_cannot_reach_is_told_through_the_next() {
        let service = NotificationService::new(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "departed-administrators-test",
            )),
        );
        let unreachable = departed_email(1, refused_smtp_port().await, &[]);
        let (port, delivered) = start_recording_smtp_server().await;
        let reachable = departed_email(2, port, &[]);
        let also_reachable = departed_email(3, port, &[]);
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let told = service
            .tell_administrators_departed(
                &[&unreachable, &reachable, &also_reachable],
                vec![
                    "admin@example.test".to_string(),
                    "root@example.test".to_string(),
                ],
                &notice,
                SECURITY_DESTINATION_TIMEOUT,
            )
            .await;

        assert_eq!(told, std::collections::HashSet::from([2]));
        let mut recipients = delivered.lock().unwrap().clone();
        recipients.sort();
        assert_eq!(recipients, vec!["admin@example.test", "root@example.test"]);
    }

    /// While an email provider still reaches the administrators, they lose
    /// nothing: one removed from another provider's recipients is not told,
    /// the other removed recipients are.
    #[tokio::test]
    async fn an_administrator_an_email_provider_still_reaches_is_not_told() {
        let service = service_with_one_administrator();
        let (port, delivered) = start_recording_smtp_server().await;
        let mut narrowed =
            departed_email(1, port, &["Lead <LEAD@example.test>", "ops@example.test"]);
        narrowed.gone = false;
        let departures = Departures {
            destinations: vec![narrowed],
            tell_administrators: false,
            temps_cloud: false,
        };
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let told = service
            .tell_departed(departures, &notice, service.lock_channel_changes().await)
            .await;

        assert_eq!(told, 1);
        assert_eq!(*delivered.lock().unwrap(), vec!["ops@example.test"]);
    }

    /// A port that accepts connections and never says anything.
    async fn silent_smtp_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        port
    }

    /// A removed email provider whose server never answers is given up on
    /// after its share of the time, and the administrators are told through
    /// the next one.
    #[tokio::test]
    async fn a_removed_provider_that_never_answers_is_given_up_on() {
        let service = NotificationService::new(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "departed-silent-carrier-test",
            )),
        );
        let silent = departed_email(1, silent_smtp_port().await, &[]);
        let (port, delivered) = start_recording_smtp_server().await;
        let reachable = departed_email(2, port, &[]);
        let notice = Notification::new("Notification channel changed or removed", "Notice");
        let started = std::time::Instant::now();

        let told = service
            .tell_administrators_departed(
                &[&silent, &reachable],
                vec![
                    "admin@example.test".to_string(),
                    "root@example.test".to_string(),
                ],
                &notice,
                std::time::Duration::from_secs(1),
            )
            .await;

        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(told, std::collections::HashSet::from([2]));
        let mut recipients = delivered.lock().unwrap().clone();
        recipients.sort();
        assert_eq!(recipients, vec!["admin@example.test", "root@example.test"]);
    }

    /// Destinations that never answer hold up only themselves: one queued
    /// behind as many dead ones as can be sent to at once is still told.
    #[tokio::test]
    async fn dead_destinations_do_not_keep_a_healthy_one_from_being_told() {
        let service = NotificationService::new(
            Arc::new(MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection()),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "departed-dead-destinations-test",
            )),
        );
        let silent = silent_smtp_port().await;
        let (port, delivered) = start_recording_smtp_server().await;
        let mut destinations: Vec<DepartedDestination> = (1..=SECURITY_SEND_CONCURRENCY as i32)
            .map(|id| {
                let mut dead = departed_email(id, silent, &["dead@example.test"]);
                dead.gone = false;
                dead
            })
            .collect();
        let mut healthy = departed_email(99, port, &["ops@example.test"]);
        healthy.gone = false;
        destinations.push(healthy);
        let departures = Departures {
            destinations,
            tell_administrators: false,
            temps_cloud: false,
        };
        let notice = Notification::new("Notification channel changed or removed", "Notice");
        let started = std::time::Instant::now();

        let told = service
            .tell_departed_within(
                departures,
                &notice,
                service.lock_channel_changes().await,
                std::time::Duration::from_secs(2),
            )
            .await;

        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(told, 1);
        assert_eq!(*delivered.lock().unwrap(), vec!["ops@example.test"]);
    }

    /// An SMTP server that takes `delay` to accept each message and records
    /// the most messages it was receiving at once.
    async fn start_counting_smtp_server(
        delay: std::time::Duration,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let receiving = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let most_seen = most.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let receiving = receiving.clone();
                let most = most.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let _ = write.write_all(b"220 slow ESMTP\r\n").await;
                    let mut in_data = false;
                    while let Ok(Some(line)) = lines.next_line().await {
                        let upper = line.to_ascii_uppercase();
                        let reply: &[u8] = if in_data {
                            if line == "." {
                                in_data = false;
                                tokio::time::sleep(delay).await;
                                receiving.fetch_sub(1, Ordering::SeqCst);
                                b"250 queued\r\n"
                            } else {
                                continue;
                            }
                        } else if upper.starts_with("MAIL FROM:") {
                            let now = receiving.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            b"250 ok\r\n"
                        } else if upper.starts_with("DATA") {
                            in_data = true;
                            b"354 go ahead\r\n"
                        } else if upper.starts_with("QUIT") {
                            let _ = write.write_all(b"221 bye\r\n").await;
                            break;
                        } else {
                            b"250 ok\r\n"
                        };
                        if write.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, most_seen)
    }

    /// A recipient queued behind as many slow sends as run at once is still
    /// reached, though the batch takes longer than the limit of one.
    #[tokio::test]
    async fn a_recipient_queued_behind_slow_sends_gets_its_own_time() {
        let (port, _) = start_counting_smtp_server(std::time::Duration::from_millis(600)).await;
        let email = smtp_test_provider(port, &[]).await;
        let recipients: Vec<String> = (0..=security_delivery::SECURITY_EMAIL_CONCURRENCY)
            .map(|index| format!("admin{index}@example.test"))
            .collect();
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let reached = security_delivery::mail_each(
            &email,
            recipients.clone(),
            std::time::Duration::from_secs(1),
            &notice,
        )
        .await
        .accepted;

        assert_eq!(reached.len(), recipients.len(), "{reached:?}");
    }

    /// Telling many recipients keeps only a few sends in flight at once.
    #[tokio::test]
    async fn sends_to_many_recipients_are_bounded() {
        let (port, most_open) =
            start_counting_smtp_server(std::time::Duration::from_millis(50)).await;
        let email = smtp_test_provider(port, &[]).await;
        let recipients: Vec<String> = (0..12)
            .map(|index| format!("admin{index}@example.test"))
            .collect();
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        let reached = security_delivery::mail_each(
            &email,
            recipients.clone(),
            std::time::Duration::from_secs(30),
            &notice,
        )
        .await
        .accepted;

        assert_eq!(reached.len(), recipients.len());
        let most_open = most_open.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            most_open <= security_delivery::SECURITY_EMAIL_CONCURRENCY,
            "{most_open} messages were being sent at once"
        );
    }

    /// An administrator with `email`: every email provider also writes to
    /// them.
    async fn store_admin(db: &DatabaseConnection, email: &str) {
        store_user(db, email, RoleType::Admin.as_str(), None).await;
    }

    async fn store_user(
        db: &DatabaseConnection,
        email: &str,
        role: &str,
        deleted_at: Option<DateTime<Utc>>,
    ) {
        let now = Utc::now();
        let role = match roles::Entity::find()
            .filter(roles::Column::Name.eq(role))
            .one(db)
            .await
            .unwrap()
        {
            Some(role) => role,
            None => roles::ActiveModel {
                name: Set(role.to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db)
            .await
            .unwrap(),
        };
        let user = users::ActiveModel {
            name: Set("Admin".to_string()),
            email: Set(email.to_string()),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            deleted_at: Set(deleted_at),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
        user_roles::ActiveModel {
            user_id: Set(user.id),
            role_id: Set(role.id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    /// A change is reported to the destinations approved after it. The ones
    /// it took away (here a provider given a new address, then approvals
    /// withdrawn) are told with the configuration they had; a
    /// destination still reached as before is not told twice.
    #[tokio::test]
    async fn a_channel_change_tells_the_destinations_it_takes_away() {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                let message = format!("{error:#}");
                if temps_test_utils::is_container_runtime_unavailable(&message) {
                    eprintln!("Skipping Docker-dependent notification test: {message}");
                    return;
                }
                panic!("Failed to set up notification test database: {message}");
            }
        };
        let db = test_db.connection_arc();
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
            "departed-destination-test",
        ));
        let service = NotificationService::new(db.clone(), encryption);
        let (port, delivered) = start_recording_smtp_server().await;
        store_admin(&db, "admin@example.test").await;
        // An administrator who is also a listed recipient of a removed
        // provider.
        store_admin(&db, "Kept@example.test").await;
        store_user(&db, "platform@example.test", "platform_admin", None).await;
        // Neither administers this instance.
        store_user(&db, "gone@example.test", "admin", Some(Utc::now())).await;
        store_user(&db, "user@example.test", "user", None).await;
        let moved = store_email_provider(&service, &db, "Moved", port, "old@example.test").await;
        let kept = store_email_provider(&service, &db, "Kept", port, "kept@example.test").await;
        // Never approved: it is not told of anything.
        store_email_provider(&service, &db, "Ordinary", port, "ordinary@example.test").await;
        for provider_id in [moved.id, kept.id] {
            temps_entities::security_notification_destinations::ActiveModel {
                provider_id: Set(Some(provider_id)),
                approved_by: Set(None),
                approved_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .unwrap();
        }
        let notice = Notification::new("Notification channel changed or removed", "Notice");

        // A provider edited without moving it (here a new sender name, as a
        // password rotation would be) is not told.
        let before = service.snapshot_destinations().await.unwrap();
        let mut rewritten: notification_providers::ActiveModel = kept.clone().into();
        rewritten.config = Set(stored_email_config_from(
            &service,
            port,
            "kept@example.test",
            Some("Temps alerts"),
        ));
        rewritten.update(db.as_ref()).await.unwrap();
        let departures = service.departed_since(before).await.unwrap();
        assert!(departures.provider_ids().is_empty(), "{departures:?}");
        assert_eq!(
            service
                .tell_departed(departures, &notice, service.lock_channel_changes().await)
                .await,
            0
        );
        assert!(delivered.lock().unwrap().is_empty());

        // A provider is given a new address.
        let before = service.snapshot_destinations().await.unwrap();
        let mut redirected: notification_providers::ActiveModel = moved.clone().into();
        redirected.config = Set(stored_email_config(&service, port, "new@example.test"));
        redirected.update(db.as_ref()).await.unwrap();
        let departures = service.departed_since(before).await.unwrap();
        let told = service
            .tell_departed(departures, &notice, service.lock_channel_changes().await)
            .await;

        assert_eq!(told, 1);
        assert_eq!(*delivered.lock().unwrap(), vec!["old@example.test"]);

        // Neither is approved any more.
        delivered.lock().unwrap().clear();
        let before = service.snapshot_destinations().await.unwrap();
        assert_eq!(before.provider_ids().len(), 2);
        temps_entities::security_notification_destinations::Entity::delete_many()
            .exec(db.as_ref())
            .await
            .unwrap();
        let departures = service.departed_since(before).await.unwrap();
        let told = service
            .tell_departed(departures, &notice, service.lock_channel_changes().await)
            .await;

        // No email provider reaches the administrators any more, so they
        // are told too, once; while one still did (the steps above) they
        // were not. The administrator the "Kept" provider lists is told as
        // an administrator, which leaves that provider nobody of its own;
        // "Moved", the first removed provider, carries the administrators'
        // notice besides its own.
        assert_eq!(told, 1);
        let mut recipients = delivered.lock().unwrap().clone();
        recipients.sort();
        assert_eq!(
            recipients,
            vec![
                "admin@example.test",
                "kept@example.test",
                "new@example.test",
                "platform@example.test"
            ]
        );
    }
}
