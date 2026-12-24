// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who receives security notifications.
//!
//! A security notification names an account, its email address and where it
//! acted from, and exists to be seen by the administrators. The notification
//! routes cannot decide who receives it: they and the providers behind them
//! can be changed by accounts that administer neither the instance nor its
//! users. So security notifications go only to the destinations an
//! administrator approved, whatever the routes say, and nobody else can
//! change an approved one. Nothing is approved until an administrator does
//! it, so an upgrade sends nothing to a channel set up for something else.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use temps_core::notifications::{NotificationData, NotificationError as CoreNotificationError};
use temps_entities::{notification_providers, security_notification_destinations};

const PROVIDER_KEY_PREFIX: &str = "provider:";
const TEMPS_CLOUD_KEY: &str = "temps_cloud";

/// One place security notifications can be sent to. Its text form is the key
/// the API uses: `provider:12`, or `temps_cloud`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SecurityDestinationId {
    /// A notification provider of this instance.
    Provider(i32),
    /// Temps Cloud's managed notifications, which have no provider row.
    TempsCloud,
}

impl SecurityDestinationId {
    /// The value of the `provider_id` column.
    pub(crate) fn provider_id(self) -> Option<i32> {
        match self {
            Self::Provider(id) => Some(id),
            Self::TempsCloud => None,
        }
    }
}

impl From<Option<i32>> for SecurityDestinationId {
    fn from(provider_id: Option<i32>) -> Self {
        provider_id.map_or(Self::TempsCloud, Self::Provider)
    }
}

impl fmt::Display for SecurityDestinationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(id) => write!(f, "{PROVIDER_KEY_PREFIX}{id}"),
            Self::TempsCloud => f.write_str(TEMPS_CLOUD_KEY),
        }
    }
}

/// A key that names no kind of destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDestinationKey;

impl FromStr for SecurityDestinationId {
    type Err = InvalidDestinationKey;

    fn from_str(key: &str) -> Result<Self, Self::Err> {
        if key == TEMPS_CLOUD_KEY {
            return Ok(Self::TempsCloud);
        }
        key.strip_prefix(PROVIDER_KEY_PREFIX)
            .and_then(|id| id.parse().ok())
            .filter(|id| *id > 0)
            .map(Self::Provider)
            .ok_or(InvalidDestinationKey)
    }
}

/// The approved destinations that can be sent to now.
#[derive(Debug, Clone, Default)]
pub struct ApprovedDestinations {
    /// Approved providers that are enabled, by ID.
    pub providers: Vec<notification_providers::Model>,
    /// Whether Temps Cloud is approved. Whether it delivers is the
    /// notification service's to know.
    pub temps_cloud: bool,
}

/// Every approval, enabled or not.
pub async fn approvals<C: ConnectionTrait>(
    db: &C,
) -> Result<HashSet<SecurityDestinationId>, DbErr> {
    Ok(security_notification_destinations::Entity::find()
        .all(db)
        .await?
        .into_iter()
        .map(|row| SecurityDestinationId::from(row.provider_id))
        .collect())
}

/// The approved destinations, with each enabled provider's configuration.
/// One statement: a provider whose approval is withdrawn can then be edited by
/// more people, so its configuration must be of the moment it was approved.
pub async fn approved<C: ConnectionTrait>(db: &C) -> Result<ApprovedDestinations, DbErr> {
    let approvals = security_notification_destinations::Entity::find()
        .find_also_related(notification_providers::Entity)
        .order_by_asc(security_notification_destinations::Column::ProviderId)
        .all(db)
        .await?;
    let mut approved = ApprovedDestinations::default();
    for (approval, provider) in approvals {
        approved.temps_cloud |= approval.provider_id.is_none();
        approved
            .providers
            .extend(provider.filter(|provider| provider.enabled));
    }
    Ok(approved)
}

/// Whether provider `provider_id` is approved, enabled or not.
pub async fn is_approved<C: ConnectionTrait>(db: &C, provider_id: i32) -> Result<bool, DbErr> {
    Ok(security_notification_destinations::Entity::find()
        .filter(security_notification_destinations::Column::ProviderId.eq(provider_id))
        .one(db)
        .await?
        .is_some())
}

/// What one attempt to deliver to one destination came to. It is the one
/// place that says who tries again: the dispatcher does for
/// [`Self::TryAgain`] alone, so a sender that makes attempts of its own
/// reports [`Self::GaveUp`] when they are used up, or [`Self::StillTrying`]
/// while it goes on making them, and the two never multiply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Accepted, for every recipient.
    Accepted,
    /// Accepted for some of the recipients and not for the others. Not tried
    /// again, which would repeat it to the ones that have it.
    Partly,
    /// Not delivered, and nothing was sent or the destination said to ask
    /// again: worth another attempt, not before `after` when it named a wait.
    TryAgain { after: Option<Duration> },
    /// Not delivered, and another attempt now would not change that: the
    /// destination rejected it for good (a revoked token, an unknown chat or
    /// path), or its sender already made the attempts it allows itself.
    GaveUp,
    /// No answer in time, the sender's own time limit included. It may have
    /// received the notification, so sending again could repeat it.
    TimedOut,
    /// It has nobody to send to.
    NoRecipient,
    /// Not delivered yet, and its sender goes on trying by itself after this
    /// attempt returned, and logs what comes of it. Not started again here.
    StillTrying,
}

/// What one attempt to deliver a security notification did at each approved
/// destination it tried.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityDeliveryAttempt {
    pub accepted: Vec<SecurityDestinationId>,
    /// The ones in `accepted` that did not reach all their recipients. Not
    /// tried again, which would repeat it to the others.
    pub partly: Vec<SecurityDestinationId>,
    /// Not delivered, and worth another attempt.
    pub refused: Vec<SecurityDestinationId>,
    /// The ones in `refused` that said how long to wait before it.
    pub retry_after: Vec<(SecurityDestinationId, Duration)>,
    /// Not delivered, and not to be tried again for this notification.
    pub gave_up: Vec<SecurityDestinationId>,
    /// Did not answer in time. It may have received the notification.
    pub timed_out: Vec<SecurityDestinationId>,
    /// Not delivered yet; their sender goes on trying by itself.
    pub still_trying: Vec<SecurityDestinationId>,
}

impl SecurityDeliveryAttempt {
    /// Add what the attempt came to at destination `id`.
    pub fn record(&mut self, id: SecurityDestinationId, outcome: DeliveryOutcome) {
        match outcome {
            DeliveryOutcome::Accepted => self.accepted.push(id),
            DeliveryOutcome::Partly => {
                self.accepted.push(id);
                self.partly.push(id);
            }
            DeliveryOutcome::TryAgain { after } => {
                self.refused.push(id);
                self.retry_after.extend(after.map(|after| (id, after)));
            }
            DeliveryOutcome::GaveUp | DeliveryOutcome::NoRecipient => self.gave_up.push(id),
            DeliveryOutcome::TimedOut => self.timed_out.push(id),
            DeliveryOutcome::StillTrying => self.still_trying.push(id),
        }
    }
}

/// Sends a security notification to the approved destinations.
#[async_trait]
pub trait SecurityEventDelivery: Send + Sync {
    /// Send `notification` once to every approved destination not in `skip`,
    /// so a retry reaches only the ones worth trying again.
    async fn deliver(
        &self,
        notification: &NotificationData,
        skip: &HashSet<SecurityDestinationId>,
    ) -> Result<SecurityDeliveryAttempt, CoreNotificationError>;

    /// Wait for the senders that went on trying `notification` by themselves
    /// ([`DeliveryOutcome::StillTrying`]), and answer for each destination
    /// whether it was delivered in the end. One that is not answered for was
    /// not.
    async fn settled(
        &self,
        _notification: &NotificationData,
    ) -> Vec<(SecurityDestinationId, bool)> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_key_reads_back_as_the_same_destination() {
        for id in [
            SecurityDestinationId::Provider(12),
            SecurityDestinationId::TempsCloud,
        ] {
            assert_eq!(id.to_string().parse(), Ok(id));
            assert_eq!(SecurityDestinationId::from(id.provider_id()), id);
        }
        for key in ["", "12", "provider:", "provider:0", "provider:-1", "cloud"] {
            assert_eq!(
                key.parse::<SecurityDestinationId>(),
                Err(InvalidDestinationKey),
                "{key}"
            );
        }
    }
}
