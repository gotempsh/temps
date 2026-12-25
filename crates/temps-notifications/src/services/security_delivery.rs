// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sending security notifications: to the destinations an administrator
//! approved ([`crate::security_events::destinations`]), never through the
//! notification routes, and without the throttle and the notification record
//! of ordinary alerts. The audit log is the record of a security event.
//!
//! The notice to a destination a change took away ([`super::departures`]) is
//! sent here too. Every one of these messages goes through
//! [`NotificationService::send_through_provider`] or
//! [`NotificationService::send_to_temps_cloud`], and every email of them
//! through [`send_to_each`], which alone decides the order, the connections,
//! the time each message has and the second try.

use std::collections::{HashSet, VecDeque};

use futures::stream::{FuturesUnordered, StreamExt};
use sea_orm::sea_query::{Expr, Query};
use temps_core::security_events::{CloudSecurityDestination, ADMINISTRATOR_ROLES};

use super::cloud_retry::StillReceives;
use super::delivery_failure::outcome_of;
use super::*;
use crate::security_events::departed::leaving_cloud_notice;
use crate::security_events::destinations::{
    self, ApprovedDestinations, DeliveryOutcome, SecurityDeliveryAttempt, SecurityDestinationId,
    SecurityEventDelivery,
};

/// Most destinations sent to at once: few enough for a small machine, enough
/// that some that never answer do not hold up the others.
pub(super) const SECURITY_SEND_CONCURRENCY: usize = 8;

/// Longest one destination may take to accept a security notification once
/// its turn comes. It holds whatever limits the provider has of its own. An
/// email provider sends one message per recipient, and each has this long, or
/// less while many wait (`message_limit`); all of them together have twice as
/// long, so that three attempts stay within the time the dispatcher gives one
/// event.
pub(super) const SECURITY_DESTINATION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Longest the last notice through Temps Cloud holds up the change that
/// switches it off, whether that change or a removed approval sends it.
pub(super) const LAST_CLOUD_NOTICE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(15);

/// Most messages of one email provider in flight at once, each on a
/// connection of its own. Mail services limit the connections of one account;
/// Exchange Online refuses a fourth.
pub(super) const SECURITY_EMAIL_CONCURRENCY: usize = 3;

/// How long a refused message waits before its second try. A connection that
/// has just sent one goes back to its pool in the meantime, so the second try
/// uses it instead of asking the server for another.
const SECOND_TRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

/// Longest wait a server may ask for and still get a second try after it. The
/// other recipients may have their message by then, and a notification that
/// reached somebody is not sent by this provider again. A longer wait would
/// take too much of the time all the messages have.
const LONGEST_SECOND_TRY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether an email provider writes to the administrators besides the
/// recipients it lists.
pub(super) enum Administrators<'a> {
    /// They come first: no listed recipient takes their time.
    First,
    /// They are told some other way: these mailboxes ([`mailbox_address`])
    /// are left out of the listed recipients too.
    LeftOut(&'a HashSet<String>),
}

/// A destination an administrator can approve, for the settings page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityDestination {
    pub id: SecurityDestinationId,
    pub name: String,
    /// The provider type; `cloud` for Temps Cloud.
    pub destination_type: String,
    /// Whether it can be sent to now.
    pub enabled: bool,
    pub approved: bool,
}

impl NotificationService {
    /// The approved destinations that can be sent to now.
    pub(crate) async fn approved_destinations(
        &self,
    ) -> std::result::Result<ApprovedDestinations, sea_orm::DbErr> {
        let mut approved = destinations::approved(self.db.as_ref()).await?;
        approved.temps_cloud &= self.cloud_notifications_available();
        Ok(approved)
    }

    /// Whether provider `provider_id` is approved to receive security
    /// notifications, enabled or not.
    pub(crate) async fn receives_security_events(
        &self,
        provider_id: i32,
    ) -> std::result::Result<bool, sea_orm::DbErr> {
        destinations::is_approved(self.db.as_ref(), provider_id).await
    }

    /// Every destination an administrator can approve: the providers, by ID,
    /// then Temps Cloud when it delivers notifications or is approved.
    pub async fn security_destinations(
        &self,
    ) -> std::result::Result<Vec<SecurityDestination>, sea_orm::DbErr> {
        let approvals = destinations::approvals(self.db.as_ref()).await?;
        let mut listed: Vec<SecurityDestination> = notification_providers::Entity::find()
            .filter(notification_providers::Column::ProviderType.ne("cloud"))
            .order_by_asc(notification_providers::Column::Id)
            .all(self.db.as_ref())
            .await?
            .into_iter()
            .map(|provider| {
                let id = SecurityDestinationId::Provider(provider.id);
                SecurityDestination {
                    id,
                    name: provider.name,
                    destination_type: provider.provider_type,
                    enabled: provider.enabled,
                    approved: approvals.contains(&id),
                }
            })
            .collect();
        let enabled = self.cloud_notifications_available();
        let approved = approvals.contains(&SecurityDestinationId::TempsCloud);
        if enabled || approved {
            listed.push(SecurityDestination {
                id: SecurityDestinationId::TempsCloud,
                name: "Temps Cloud".to_string(),
                destination_type: "cloud".to_string(),
                enabled,
                approved,
            });
        }
        Ok(listed)
    }

    pub(super) fn temps_cloud_provider(&self) -> Option<TempsCloudProvider> {
        self.cloud
            .as_ref()
            .filter(|cloud| cloud.notifications_enabled())
            .map(|cloud| TempsCloudProvider {
                cloud: cloud.clone(),
            })
    }

    /// Send to one destination, `None` for Temps Cloud, in `within`.
    async fn send_to_destination(
        &self,
        id: SecurityDestinationId,
        provider: Option<&notification_providers::Model>,
        cloud: Option<&TempsCloudProvider>,
        notification: &Notification,
        within: std::time::Duration,
    ) -> DeliveryOutcome {
        let send = async {
            match (provider, cloud) {
                (Some(provider), _) => {
                    let config = self.stored_config(provider).ok_or_else(|| {
                        NotificationError::ConfigDecryption {
                            provider_id: Some(provider.id),
                            reason: "the stored configuration cannot be read".to_string(),
                        }
                    })?;
                    let to = Administrators::First;
                    self.send_through_provider(provider, &config, to, notification, within)
                        .await
                }
                (None, Some(cloud)) => Ok(self.send_cloud_copy(cloud, notification, within).await),
                // Never listed without its sender.
                (None, None) => Ok(DeliveryOutcome::GaveUp),
            }
        };
        outcome_at(id, within, send.await)
    }

    /// Send through `provider`. An email or Cloudflare provider writes one
    /// message to each recipient in `config`, its configuration or a copy
    /// narrowed to some of them, and each message has a limit of its own.
    /// Any other type sends one message as it is stored, `within` a limit
    /// that covers loading it too: a webhook looks its host up in DNS to
    /// load.
    pub(super) async fn send_through_provider(
        &self,
        provider: &notification_providers::Model,
        config: &serde_json::Value,
        administrators: Administrators<'_>,
        notification: &Notification,
        within: std::time::Duration,
    ) -> Result<DeliveryOutcome> {
        match provider.provider_type.as_str() {
            "email" => {
                let email = self.email_from_config(provider.id, config).await?;
                let listed = email.to_addresses.iter().cloned();
                let mailboxes = match administrators {
                    Administrators::First => {
                        let mut mailboxes = administrator_addresses(self.db.as_ref())
                            .await
                            .map_err(NotificationError::database("get administrators"))?;
                        mailboxes.extend(listed);
                        mailboxes
                    }
                    Administrators::LeftOut(told) => listed
                        .filter(|address| !told.contains(&departures::mailbox_address(address)))
                        .collect(),
                };
                mail_each(&email, mailboxes, within, notification)
                    .await
                    .into_outcome(provider.id)
            }
            "cloudflare" => {
                let cloudflare: CloudflareProvider = serde_json::from_value(config.clone())
                    .map_err(|error| NotificationError::ConfigParse {
                        provider_id: Some(provider.id),
                        reason: config_parse_reason(&error),
                    })?;
                send_through_cloudflare(provider.id, &cloudflare, notification, within).await
            }
            _ => {
                sent_within(within, async {
                    self.load_provider(provider).await?.send(notification).await
                })
                .await
            }
        }
    }

    /// Send one message to Temps Cloud, `within` at most, with the few quick
    /// attempts its client makes and nothing after them: the last notice
    /// before it is switched off, which cannot be sent later.
    pub(super) async fn send_to_temps_cloud(
        cloud: &TempsCloudProvider,
        notification: &Notification,
        within: std::time::Duration,
    ) -> Result<DeliveryOutcome> {
        sent_within(within, cloud.send(notification)).await
    }

    /// Send Temps Cloud its copy of a security notification, and keep trying
    /// for a while when it cannot take it now ([`cloud_retry`]), as long as
    /// it is still approved, linked and switched on.
    async fn send_cloud_copy(
        &self,
        cloud: &TempsCloudProvider,
        notification: &Notification,
        within: std::time::Duration,
    ) -> DeliveryOutcome {
        let (db, asked) = (self.db.clone(), cloud.clone());
        let still_receives = move || {
            let (db, cloud) = (db.clone(), asked.clone());
            async move { cloud_still_receives(db.as_ref(), &cloud).await }
        };
        self.cloud_retries
            .send(cloud, notification, within, still_receives)
            .await
    }

    async fn deliver_security_event(
        &self,
        notification: &Notification,
        skip: &HashSet<SecurityDestinationId>,
        within: std::time::Duration,
    ) -> std::result::Result<SecurityDeliveryAttempt, sea_orm::DbErr> {
        let approved = self.approved_destinations().await?;
        let cloud = approved
            .temps_cloud
            .then(|| self.temps_cloud_provider())
            .flatten();
        let remaining: Vec<(
            SecurityDestinationId,
            Option<&notification_providers::Model>,
        )> = approved
            .providers
            .iter()
            .map(|provider| (SecurityDestinationId::Provider(provider.id), Some(provider)))
            .chain(
                cloud
                    .is_some()
                    .then_some((SecurityDestinationId::TempsCloud, None)),
            )
            .filter(|(id, _)| !skip.contains(id))
            .collect();
        let cloud = cloud.as_ref();
        let sending = tokio::sync::Semaphore::new(SECURITY_SEND_CONCURRENCY);
        let sending = &sending;
        let sent =
            futures::future::join_all(remaining.into_iter().map(|(id, provider)| async move {
                let Ok(_permit) = sending.acquire().await else {
                    return (id, DeliveryOutcome::TryAgain { after: None });
                };
                let sent = self
                    .send_to_destination(id, provider, cloud, notification, within)
                    .await;
                (id, sent)
            }))
            .await;
        let mut attempt = SecurityDeliveryAttempt::default();
        for (id, outcome) in sent {
            attempt.record(id, outcome);
        }
        Ok(attempt)
    }
}

/// Whether Temps Cloud, approved when the notification was first sent, still
/// receives security notifications.
async fn cloud_still_receives(
    db: &DatabaseConnection,
    cloud: &TempsCloudProvider,
) -> StillReceives {
    if !cloud.can_send() {
        return StillReceives::No;
    }
    match destinations::approvals(db).await {
        Ok(approvals) if approvals.contains(&SecurityDestinationId::TempsCloud) => {
            StillReceives::Yes
        }
        Ok(_) => StillReceives::No,
        Err(error) => {
            warn!(
                %error,
                "could not read whether Temps Cloud still receives security notifications; the one waiting for it is not sent now"
            );
            StillReceives::Unknown
        }
    }
}

/// What a send to destination `id` came to, logged: an error is read by its
/// type ([`outcome_of`]), so a sender's own time limit is a destination that
/// did not answer and a permanent rejection is not asked again.
pub(super) fn outcome_at(
    id: SecurityDestinationId,
    within: std::time::Duration,
    sent: Result<DeliveryOutcome>,
) -> DeliveryOutcome {
    let (outcome, error) = match sent {
        Ok(outcome) => (outcome, None),
        Err(error) => (outcome_of(&error), Some(error)),
    };
    let error = error.map(|error| error.to_string()).unwrap_or_default();
    match outcome {
        // Its sender logged why and what it does next.
        DeliveryOutcome::Accepted | DeliveryOutcome::Partly | DeliveryOutcome::StillTrying => {}
        DeliveryOutcome::TimedOut => warn!(
            destination = %id,
            timeout_secs = within.as_secs(),
            error = %error,
            "a destination did not accept a security notification in time; it may have received it"
        ),
        DeliveryOutcome::NoRecipient => warn!(
            destination = %id,
            "a destination has no recipient to send a security notification to"
        ),
        DeliveryOutcome::TryAgain { after } => warn!(
            destination = %id,
            error = %error,
            retry_after_secs = after.map(|after| after.as_secs()),
            "a destination did not accept a security notification"
        ),
        DeliveryOutcome::GaveUp => warn!(
            destination = %id,
            error = %error,
            "a destination did not accept a security notification and is not tried again for it"
        ),
    }
    outcome
}

/// The email addresses of everyone who holds one of [`ADMINISTRATOR_ROLES`],
/// which every email provider also writes security notifications to. Ordinary
/// notifications go to the `admin` role alone (`admin_users`).
pub(super) async fn administrator_addresses(
    db: &DatabaseConnection,
) -> std::result::Result<Vec<String>, sea_orm::DbErr> {
    let administrators = Query::select()
        .column((user_roles::Entity, user_roles::Column::UserId))
        .from(user_roles::Entity)
        .inner_join(
            roles::Entity,
            Expr::col((roles::Entity, roles::Column::Id))
                .equals((user_roles::Entity, user_roles::Column::RoleId)),
        )
        .and_where(
            Expr::col((roles::Entity, roles::Column::Name))
                .is_in(ADMINISTRATOR_ROLES.iter().copied()),
        )
        .to_owned();
    Ok(users::Entity::find()
        .filter(users::Column::Id.in_subquery(administrators))
        .filter(users::Column::DeletedAt.is_null())
        .all(db)
        .await?
        .into_iter()
        .map(|user| user.email)
        .filter(|email| !email.trim().is_empty())
        .collect())
}

/// Send through a Cloudflare email provider to its recipients, each message
/// with a limit of its own.
async fn send_through_cloudflare(
    provider_id: i32,
    cloudflare: &CloudflareProvider,
    notification: &Notification,
    within: std::time::Duration,
) -> Result<DeliveryOutcome> {
    let mailboxes = cloudflare.to_addresses.clone();
    send_to_each(
        mailboxes,
        within,
        || Ok(cloudflare.clone()),
        |mut sender, mailbox| async move {
            sender.to_addresses = vec![mailbox];
            sender.send(notification).await
        },
    )
    .await
    .into_outcome(provider_id)
}

/// Send through `email` to exactly `mailboxes`; see [`send_to_each`].
pub(super) async fn mail_each(
    email: &EmailProvider,
    mailboxes: Vec<String>,
    within: std::time::Duration,
    notification: &Notification,
) -> SentToEach {
    // Each sender has a connection pool of its own, so that one given up on
    // takes its connection with it.
    let open = || {
        let mut sender = email.clone();
        sender.initialize_mailer(email.db.clone())?;
        Ok(sender)
    };
    send_to_each(mailboxes, within, open, |sender, mailbox| async move {
        sender.send_only_to(notification, vec![mailbox]).await
    })
    .await
}

/// What became of the messages of one [`send_to_each`].
pub(super) struct SentToEach {
    /// The mailboxes whose message was accepted.
    pub(super) accepted: HashSet<String>,
    refused: usize,
    timed_out: usize,
    /// Why a message was refused. While the refusal of any of them can pass
    /// it is one that can: the others do not take its next attempt away.
    error: Option<NotificationError>,
}

impl SentToEach {
    /// As one send: accepted, or partly, when anyone was reached, since
    /// sending again would repeat it to them.
    pub(super) fn into_outcome(self, provider_id: i32) -> Result<DeliveryOutcome> {
        if !self.accepted.is_empty() {
            if self.refused + self.timed_out == 0 {
                return Ok(DeliveryOutcome::Accepted);
            }
            warn!(
                provider_id,
                accepted = self.accepted.len(),
                refused = self.refused,
                timed_out = self.timed_out,
                "an email provider sent a security notification to only some of its recipients"
            );
            return Ok(DeliveryOutcome::Partly);
        }
        if self.timed_out > 0 {
            return Ok(DeliveryOutcome::TimedOut);
        }
        if self.refused == 0 {
            return Ok(DeliveryOutcome::NoRecipient);
        }
        Err(self
            .error
            .unwrap_or(NotificationError::TransactionalUndelivered))
    }
}

/// How long the next message may take with `left` until the deadline and
/// `unfinished` messages, itself and those being sent included, sent
/// `at_once` at a time: an equal share, so that recipients the server never
/// answers for leave time for the ones behind them. At most `within`, and at
/// least a third of it, which a slow server may need.
fn message_limit(
    left: std::time::Duration,
    unfinished: usize,
    at_once: usize,
    within: std::time::Duration,
) -> std::time::Duration {
    let rounds = u32::try_from(unfinished.div_ceil(at_once.max(1)))
        .unwrap_or(u32::MAX)
        .max(1);
    (left / rounds).clamp(within / 3, within)
}

/// Send one message to each of `mailboxes` with `send`, in their order, each
/// in `within` or its share of the time ([`message_limit`]), all of them in
/// twice that: one the server never answers for does not keep the others from
/// theirs. A message refused for a reason that can pass is tried once more, at
/// once and after the others: a mail server that has one connection too many
/// takes it then. When the server said how long to wait, that is kept if it is
/// at most [`LONGEST_SECOND_TRY_WAIT`]; a longer wait, and those between
/// attempts, are the dispatcher's. One that cannot be sent whenever it is
/// tried is not tried again. A message whose own request timed out counts as
/// one that was not answered, and is not sent again.
///
/// `open` makes a sender, which is used for one message at a time and again
/// for the next. One that did not answer in time is not used again: its
/// connection is still waiting for that answer.
async fn send_to_each<S, F>(
    mut mailboxes: Vec<String>,
    within: std::time::Duration,
    open: impl Fn() -> Result<S>,
    send: impl Fn(S, String) -> F,
) -> SentToEach
where
    S: Clone,
    F: std::future::Future<Output = Result<()>>,
{
    // One message per mailbox: an administrator who is also listed, with a
    // display name or in another case, is the same mailbox.
    let mut listed = HashSet::new();
    mailboxes.retain(|mailbox| listed.insert(departures::mailbox_address(mailbox)));
    let total = mailboxes.len();
    let deadline = tokio::time::Instant::now() + within * 2;
    let (open, send) = (&open, &send);
    let attempt = |known: Option<S>,
                   mailbox: String,
                   again: Option<tokio::time::Instant>,
                   limit| async move {
        let accepted_before = known.is_some();
        let sender = match known.map_or_else(open, Ok) {
            Ok(sender) => sender,
            Err(error) => return (None, mailbox, again, Ok(Err(error))),
        };
        if let Some(not_before) = again {
            let paused = tokio::time::Instant::now() + SECOND_TRY_PAUSE;
            tokio::time::sleep_until(not_before.max(paused)).await;
        }
        let sent = tokio::time::timeout(limit, send(sender.clone(), mailbox.clone())).await;
        // Only a sender the server has accepted a message from is kept.
        let keep = accepted_before || matches!(sent, Ok(Ok(())));
        (keep.then_some(sender), mailbox, again, sent)
    };
    // Each with the time it may be sent from when it is a second try: waits
    // the server asked for at once are over at once.
    let mut waiting: VecDeque<(String, Option<tokio::time::Instant>)> = mailboxes
        .into_iter()
        .map(|mailbox| (mailbox, None))
        .collect();
    let mut idle: Vec<S> = Vec::new();
    let mut at_once = SECURITY_EMAIL_CONCURRENCY;
    let mut sending = FuturesUnordered::new();
    let (mut accepted, mut refused) = (HashSet::new(), 0);
    let mut refusal: Option<NotificationError> = None;
    loop {
        while sending.len() < at_once {
            let limit = message_limit(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                sending.len() + waiting.len(),
                at_once,
                within,
            );
            // Second tries come after every first one, and one at a time.
            let Some((mailbox, again)) =
                waiting.pop_front_if(|(_, again)| again.is_none() || sending.is_empty())
            else {
                break;
            };
            sending.push(attempt(idle.pop(), mailbox, again, limit));
        }
        let Ok(Some((sender, mailbox, again, sent))) =
            tokio::time::timeout_at(deadline, sending.next()).await
        else {
            break;
        };
        match sent {
            Ok(Ok(())) => {
                accepted.insert(mailbox);
                idle.extend(sender);
            }
            // The sender's own time limit: the message may have arrived.
            Ok(Err(error)) if outcome_of(&error) == DeliveryOutcome::TimedOut => {}
            Ok(Err(error)) => {
                let wait = match outcome_of(&error) {
                    DeliveryOutcome::TryAgain { after } => Some(after.unwrap_or_default()),
                    _ => None,
                };
                let second_try = wait
                    .filter(|_| again.is_none())
                    .filter(|wait| *wait <= LONGEST_SECOND_TRY_WAIT)
                    .map(|wait| tokio::time::Instant::now() + wait);
                idle.extend(sender);
                if second_try.is_none() {
                    refused += 1;
                    if wait.is_some() || refusal.is_none() {
                        refusal = Some(error);
                    }
                } else {
                    // Perhaps one connection too many for the server, which
                    // other mail of this account may also be using: send
                    // fewer at once, and this one again after the others.
                    at_once = at_once.saturating_sub(1).max(1);
                    waiting.push_back((mailbox, second_try));
                }
            }
            Err(_) => {}
        }
    }
    SentToEach {
        timed_out: total - accepted.len() - refused,
        accepted,
        refused,
        error: refusal,
    }
}

async fn sent_within(
    within: std::time::Duration,
    send: impl std::future::Future<Output = Result<()>>,
) -> Result<DeliveryOutcome> {
    match tokio::time::timeout(within, send).await {
        Ok(sent) => sent.map(|()| DeliveryOutcome::Accepted),
        Err(_) => Ok(DeliveryOutcome::TimedOut),
    }
}

#[async_trait]
impl SecurityEventDelivery for NotificationService {
    async fn deliver(
        &self,
        notification: &NotificationData,
        skip: &HashSet<SecurityDestinationId>,
    ) -> std::result::Result<SecurityDeliveryAttempt, CoreNotificationError> {
        self.deliver_security_event(
            &notification_from_core(notification.clone()),
            skip,
            SECURITY_DESTINATION_TIMEOUT,
        )
        .await
        .map_err(|error| {
            CoreNotificationError::SendError(format!(
                "could not read the destinations approved for security notifications: {error}"
            ))
        })
    }

    async fn settled(&self, notification: &NotificationData) -> Vec<(SecurityDestinationId, bool)> {
        self.cloud_retries
            .settled(&notification.id)
            .await
            .map(|delivered| (SecurityDestinationId::TempsCloud, delivered))
            .into_iter()
            .collect()
    }
}

#[async_trait]
impl CloudSecurityDestination for NotificationService {
    async fn is_approved(&self) -> bool {
        match destinations::approvals(self.db.as_ref()).await {
            Ok(approvals) => approvals.contains(&SecurityDestinationId::TempsCloud),
            Err(error) => {
                warn!(
                    error = %error,
                    "could not read whether Temps Cloud is approved for security notifications; its change is reported as if it were"
                );
                true
            }
        }
    }

    async fn tell_before_leaving(
        &self,
        operation: &'static str,
        actor: &str,
        ip_address: Option<&str>,
    ) {
        // An approval being removed holds this until its own last notice
        // through Temps Cloud was attempted. The caller holds Cloud's lock,
        // which no channel change takes, so the two cannot wait for each
        // other.
        let approved = {
            let _channel_change = self.lock_channel_changes().await;
            self.approved_destinations().await
        };
        match approved {
            Ok(approved) if approved.temps_cloud => {}
            Ok(_) => return,
            Err(error) => {
                warn!(
                    error = %error,
                    "could not read whether Temps Cloud receives security notifications; it is not told that it is switched off"
                );
                return;
            }
        }
        if let Some(notice) = leaving_cloud_notice(operation, actor, ip_address, Utc::now()) {
            self.tell_temps_cloud_departed(&notice, LAST_CLOUD_NOTICE_TIMEOUT)
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::tests::{
        refused_smtp_port, service_with_managed_sender, start_recording_smtp_server,
        start_smtp_server_allowing, MockManagedNotificationSender,
    };
    use sea_orm::MockDatabase;
    use std::sync::Mutex;
    use temps_core::security_events::CLOUD_DISCONNECTED_OPERATION;
    use temps_entities::security_notification_destinations;

    fn approval(id: i32, provider_id: Option<i32>) -> security_notification_destinations::Model {
        security_notification_destinations::Model {
            id,
            provider_id,
            approved_by: Some(1),
            approved_at: Utc::now(),
        }
    }

    /// The lookup of a webhook's host counts against the time limit, so one
    /// that hangs does not hold up the destinations behind it.
    #[test]
    fn loading_a_webhook_counts_against_its_time_limit() {
        // Lookups run on the blocking threads. The only one is kept busy, so
        // this lookup cannot answer until `release` is dropped.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        runtime.spawn_blocking(move || released.recv());

        let encryption = encryption();
        let mut webhook = email_provider(&encryption, 1, 1, "ops@example.test");
        webhook.provider_type = "webhook".to_string();
        webhook.config = encryption
            .encrypt_string(r#"{"url": "https://hooks.example.invalid/alerts"}"#)
            .unwrap();
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection();
        let service = NotificationService::new(Arc::new(db), encryption);

        let sent = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                service.send_through_provider(
                    &webhook,
                    &service.stored_config(&webhook).unwrap(),
                    Administrators::First,
                    &notice(),
                    std::time::Duration::from_millis(50),
                ),
            )
            .await
        });
        drop(release);

        assert!(matches!(sent, Ok(Ok(DeliveryOutcome::TimedOut))));
    }

    /// The approvals of `providers`, each read with its provider.
    fn approved_providers(
        providers: Vec<notification_providers::Model>,
    ) -> Vec<(
        security_notification_destinations::Model,
        Option<notification_providers::Model>,
    )> {
        providers
            .into_iter()
            .map(|provider| (approval(provider.id, Some(provider.id)), Some(provider)))
            .collect()
    }

    fn email_provider(
        encryption: &temps_core::EncryptionService,
        id: i32,
        port: u16,
        recipient: &str,
    ) -> notification_providers::Model {
        email_provider_to(encryption, id, port, &[recipient])
    }

    fn email_provider_to(
        encryption: &temps_core::EncryptionService,
        id: i32,
        port: u16,
        recipients: &[&str],
    ) -> notification_providers::Model {
        let now = Utc::now();
        let config = serde_json::json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "username": null,
            "password": null,
            "from_address": "temps@example.test",
            "from_name": null,
            "to_addresses": recipients,
            "tls_mode": "None",
            "starttls_required": false,
            "accept_invalid_certs": false,
        });
        notification_providers::Model {
            id,
            name: format!("Provider {id}"),
            provider_type: "email".to_string(),
            config: encryption.encrypt_string(&config.to_string()).unwrap(),
            enabled: true,
            created_at: now,
            updated_at: now,
        }
    }

    fn encryption() -> Arc<temps_core::EncryptionService> {
        Arc::new(temps_core::EncryptionService::new_from_password(
            "security-delivery-test",
        ))
    }

    fn notice() -> Notification {
        Notification::new(
            "Administrator created or promoted",
            "Ada gave a user a role.",
        )
    }

    const WITHIN: std::time::Duration = std::time::Duration::from_secs(20);

    /// No approval: nothing is sent, whatever providers and routes exist. The
    /// database answers only the approvals query, so reading a route or a
    /// provider would fail the send.
    #[tokio::test]
    async fn without_an_approved_destination_nothing_is_sent() {
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<security_notification_destinations::Model>::new()]);
        let service = NotificationService::new(Arc::new(db.into_connection()), encryption());

        let attempt = service
            .deliver_security_event(&notice(), &HashSet::new(), WITHIN)
            .await
            .unwrap();

        assert_eq!(attempt, SecurityDeliveryAttempt::default());
    }

    /// One approved destination works and one refuses: the attempt names
    /// each, and the next one leaves out the destination that accepted.
    #[tokio::test]
    async fn a_retry_reaches_only_the_destination_that_failed() {
        let encryption = encryption();
        let (port, delivered) = start_recording_smtp_server().await;
        let dead_port = refused_smtp_port().await;
        let approvals = approved_providers(vec![
            email_provider(&encryption, 1, port, "ops@example.test"),
            email_provider(&encryption, 2, dead_port, "audit@example.test"),
        ]);
        let nobody = Vec::<users::Model>::new;
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approvals.clone()])
            // Every email provider also looks up the administrators.
            .append_query_results([nobody(), nobody()])
            .append_query_results([approvals])
            .append_query_results([nobody()]);
        let service = NotificationService::new(Arc::new(db.into_connection()), encryption);

        let first = service
            .deliver_security_event(&notice(), &HashSet::new(), WITHIN)
            .await
            .unwrap();
        assert_eq!(first.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(first.refused, vec![SecurityDestinationId::Provider(2)]);

        let second = service
            .deliver_security_event(&notice(), &first.accepted.into_iter().collect(), WITHIN)
            .await
            .unwrap();
        assert!(second.accepted.is_empty(), "{second:?}");
        assert_eq!(second.refused, vec![SecurityDestinationId::Provider(2)]);
        assert_eq!(*delivered.lock().unwrap(), vec!["ops@example.test"]);
    }

    /// A server that never answers for some recipients: the others are told,
    /// once, and the provider counts as having accepted it, so nobody is sent
    /// it again. One that answers for nobody counts as timed out.
    #[tokio::test]
    async fn a_recipient_the_server_never_answers_for_does_not_cost_the_others_theirs() {
        let encryption = encryption();
        let (port, delivered) = start_recording_smtp_server().await;
        let providers = vec![
            email_provider_to(
                &encryption,
                1,
                port,
                &["ada@example.test", "stall@example.test", "zoe@example.test"],
            ),
            email_provider(&encryption, 2, port, "stall@example.test"),
        ];
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approved_providers(providers)])
            .append_query_results(vec![Vec::<users::Model>::new(); 2]);
        let service = NotificationService::new(Arc::new(db.into_connection()), encryption);

        let attempt = service
            .deliver_security_event(
                &notice(),
                &HashSet::new(),
                std::time::Duration::from_secs(3),
            )
            .await
            .unwrap();

        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(
            attempt.partly, attempt.accepted,
            "one recipient was not told"
        );
        assert_eq!(attempt.timed_out, vec![SecurityDestinationId::Provider(2)]);
        let mut told = delivered.lock().unwrap().clone();
        told.sort();
        assert_eq!(told, ["ada@example.test", "zoe@example.test"]);
    }

    mod cloud_outage;
    mod refused_for_good;
    mod same_mailbox;
    mod second_try;

    /// Send through one email provider to `recipients`, and return what the
    /// provider counts as with the recipients the server accepted.
    async fn told_through_one_provider(
        server: (u16, Arc<Mutex<Vec<String>>>),
        recipients: &[&str],
        within: std::time::Duration,
    ) -> (SecurityDeliveryAttempt, Vec<String>) {
        told_with_administrators(server, recipients, &[], within).await
    }

    async fn told_with_administrators(
        (port, delivered): (u16, Arc<Mutex<Vec<String>>>),
        recipients: &[&str],
        administrators: &[&str],
        within: std::time::Duration,
    ) -> (SecurityDeliveryAttempt, Vec<String>) {
        let administrators: Vec<users::Model> = administrators
            .iter()
            .map(|email| crate::services::tests::user_with_email(email))
            .collect();
        let encryption = encryption();
        let provider = email_provider_to(&encryption, 1, port, recipients);
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approved_providers(vec![provider])])
            .append_query_results([administrators]);
        let service = NotificationService::new(Arc::new(db.into_connection()), encryption);
        let attempt = service
            .deliver_security_event(&notice(), &HashSet::new(), within)
            .await
            .unwrap();
        let mut told = delivered.lock().unwrap().clone();
        told.sort();
        (attempt, told)
    }

    /// An email provider that lists nobody still reaches everyone with an
    /// administrator role, platform administrators included, and not an
    /// account that was deleted.
    #[tokio::test]
    async fn every_administrator_role_receives_security_email() {
        let encryption = encryption();
        let (port, delivered) = start_recording_smtp_server().await;
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approved_providers(vec![email_provider_to(
                &encryption,
                1,
                port,
                &[],
            )])])
            .append_query_results([vec![crate::services::tests::user_with_email(
                "platform@example.test",
            )]]);
        let db = Arc::new(db.into_connection());
        let service = NotificationService::new(db.clone(), encryption);

        let attempt = service
            .deliver_security_event(&notice(), &HashSet::new(), WITHIN)
            .await
            .unwrap();

        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(*delivered.lock().unwrap(), vec!["platform@example.test"]);
        drop(service);
        let log = Arc::try_unwrap(db).unwrap().into_transaction_log();
        let query = log.last().unwrap().statements()[0].to_string();
        for role in ADMINISTRATOR_ROLES {
            assert!(query.contains(&format!("'{role}'")), "{role}: {query}");
        }
        assert!(query.contains(r#""deleted_at" IS NULL"#), "{query}");
    }

    /// A mail server that limits the connections of one account, as Exchange
    /// Online does at three, also when other mail already uses some of them:
    /// every recipient is told, once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_limits_connections_still_gets_a_message_to_everybody() {
        let recipients: Vec<String> = (1..=9).map(|n| format!("admin{n}@example.test")).collect();
        let recipients: Vec<&str> = recipients.iter().map(String::as_str).collect();
        for allowed in [3, 2, 1] {
            let (attempt, told) = told_through_one_provider(
                start_smtp_server_allowing(allowed).await,
                &recipients,
                WITHIN,
            )
            .await;
            assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
            assert!(attempt.partly.is_empty(), "{attempt:?}");
            assert_eq!(told, recipients, "{allowed} connections allowed");
        }
    }

    /// A recipient the server refuses for good is asked for once
    /// (`tests/refused_for_good.rs`), and the others are told once.
    #[tokio::test]
    async fn a_recipient_refused_for_good_does_not_keep_the_others_from_theirs() {
        let (attempt, told) = told_through_one_provider(
            start_recording_smtp_server().await,
            &[
                "ada@example.test",
                "reject@example.test",
                "zoe@example.test",
            ],
            WITHIN,
        )
        .await;
        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(
            attempt.partly, attempt.accepted,
            "one recipient was not told"
        );
        assert_eq!(told, ["ada@example.test", "zoe@example.test"]);
    }

    /// More recipients the server never answers for than messages sent at
    /// once, all before one it does answer for: that one gets a connection
    /// that is not still waiting for somebody else's answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_given_up_on_is_not_used_for_the_next_recipient() {
        let (attempt, told) = told_through_one_provider(
            start_recording_smtp_server().await,
            &[
                "stall1@example.test",
                "stall2@example.test",
                "stall3@example.test",
                "stall4@example.test",
                "zoe@example.test",
            ],
            std::time::Duration::from_secs(3),
        )
        .await;
        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(told, ["zoe@example.test"]);
    }

    /// Three times as many recipients the server never answers for as
    /// messages sent at once, all before one it does answer for: they share
    /// the time, so that one is still told.
    #[tokio::test(flavor = "multi_thread")]
    async fn many_recipients_never_answered_for_leave_time_for_the_last_one() {
        let mut recipients: Vec<String> =
            (1..=9).map(|n| format!("stall{n}@example.test")).collect();
        recipients.push("zoe@example.test".to_string());
        let recipients: Vec<&str> = recipients.iter().map(String::as_str).collect();
        let (attempt, told) = told_through_one_provider(
            start_recording_smtp_server().await,
            &recipients,
            std::time::Duration::from_secs(4),
        )
        .await;
        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(told, ["zoe@example.test"]);
    }

    /// More listed recipients the server never answers for than there is
    /// time for: the administrators are written to before them.
    #[tokio::test(flavor = "multi_thread")]
    async fn administrators_are_told_before_the_listed_recipients() {
        let stalled: Vec<String> = (1..=30).map(|n| format!("stall{n}@example.test")).collect();
        let stalled: Vec<&str> = stalled.iter().map(String::as_str).collect();
        let (attempt, told) = told_with_administrators(
            start_recording_smtp_server().await,
            &stalled,
            &["zoe@example.test"],
            std::time::Duration::from_secs(3),
        )
        .await;
        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(1)]);
        assert_eq!(told, ["zoe@example.test"]);
    }

    #[test]
    fn a_message_has_its_share_of_the_time_left() {
        let seconds = std::time::Duration::from_secs;
        // (seconds left, unfinished messages, limit): three at once, 30 s each.
        for (left, unfinished, limit) in [
            (60, 1, 30),
            (60, 6, 30),
            (60, 7, 20),
            (60, 100, 10),
            (20, 3, 20),
            (0, 1, 10),
        ] {
            assert_eq!(
                message_limit(seconds(left), unfinished, 3, seconds(30)),
                seconds(limit),
                "{unfinished} messages in {left} s"
            );
        }
    }

    /// The same for Cloudflare, which also sends one message per recipient.
    #[tokio::test]
    async fn a_cloudflare_recipient_never_answered_for_does_not_cost_the_others_theirs() {
        use wiremock::matchers::body_partial_json;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (recipient, delay) in [("ada", 0), ("stall", 60), ("zoe", 0)] {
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
        let provider = CloudflareProvider {
            account_id: "account".to_string(),
            api_token: "token".to_string(),
            from_address: "temps@example.test".to_string(),
            from_name: None,
            to_addresses: ["ada", "stall", "zoe"]
                .map(|name| format!("{name}@example.test"))
                .to_vec(),
            api_base: Some(server.uri()),
        };

        let within = std::time::Duration::from_secs(10);
        let sent = send_through_cloudflare(1, &provider, &notice(), within)
            .await
            .unwrap();
        assert!(matches!(sent, DeliveryOutcome::Partly));
    }

    /// Temps Cloud approved, its notifications switched on, and the instance
    /// linked or not. Disconnecting leaves the switch and the approval as
    /// they were, but nothing can be sent there.
    #[tokio::test]
    async fn temps_cloud_receives_only_while_the_instance_is_linked() {
        for linked in [true, false] {
            let cloud = Arc::new(MockManagedNotificationSender::new(true, linked));
            let with_provider = || {
                [vec![(
                    approval(1, None),
                    None::<notification_providers::Model>,
                )]]
            };
            let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![approval(1, None)]])
                .append_query_results([Vec::<notification_providers::Model>::new()])
                .append_query_results(with_provider())
                .append_query_results(with_provider());
            let service = service_with_managed_sender(
                Arc::new(db.into_connection()),
                encryption(),
                cloud.clone(),
            );

            let listed = service.security_destinations().await.unwrap();
            assert_eq!(listed.len(), 1);
            assert!(listed[0].approved);
            assert_eq!(listed[0].enabled, linked);

            let attempt = service
                .deliver_security_event(&notice(), &HashSet::new(), WITHIN)
                .await
                .unwrap();
            assert_eq!(attempt.accepted.len(), usize::from(linked));
            assert!(attempt.refused.is_empty(), "{attempt:?}");

            // Sent before the change, so it must not say the change was made.
            service
                .tell_before_leaving(CLOUD_DISCONNECTED_OPERATION, "Ada", None)
                .await;
            let requests = cloud.requests.lock().unwrap();
            assert_eq!(requests.len(), 2 * usize::from(linked));
            if let Some(last) = requests.last() {
                assert!(
                    last.message
                        .contains("Ada asked to disconnect this instance from Temps Cloud."),
                    "{}",
                    last.message
                );
            }
        }
    }

    /// Accepts connections and never says a word, like a server that hangs.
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

    /// Three destinations that never answer, listed before one that does:
    /// the last one gets the notification while they are still waited for,
    /// and together they cost the time of one.
    #[tokio::test]
    async fn destinations_that_never_answer_do_not_hold_up_the_others() {
        let encryption = encryption();
        let silent = silent_smtp_port().await;
        let (port, delivered) = start_recording_smtp_server().await;
        let mut providers: Vec<_> = (1..=3)
            .map(|id| email_provider(&encryption, id, silent, "silent@example.test"))
            .collect();
        providers.push(email_provider(&encryption, 4, port, "ops@example.test"));
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approved_providers(providers)])
            .append_query_results(vec![Vec::<users::Model>::new(); 4]);
        let service = NotificationService::new(Arc::new(db.into_connection()), encryption);

        let within = std::time::Duration::from_secs(3);
        let started = std::time::Instant::now();
        let attempt = service
            .deliver_security_event(&notice(), &HashSet::new(), within)
            .await
            .unwrap();

        assert_eq!(attempt.accepted, vec![SecurityDestinationId::Provider(4)]);
        assert_eq!(
            attempt.timed_out,
            (1..=3)
                .map(SecurityDestinationId::Provider)
                .collect::<Vec<_>>()
        );
        assert!(attempt.refused.is_empty(), "{attempt:?}");
        assert!(
            started.elapsed() < within * 2,
            "the destinations were waited for one after another"
        );
        assert_eq!(*delivered.lock().unwrap(), vec!["ops@example.test"]);
    }
}
