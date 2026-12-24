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
mod tests;
