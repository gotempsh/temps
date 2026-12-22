// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Sending security notifications: to the destinations an administrator
//! approved ([`crate::security_events::destinations`]), never through the
//! notification routes, and without the throttle and the notification record
//! of ordinary alerts. The audit log is the record of a security event.

use std::collections::HashSet;

use temps_core::security_events::CloudSecurityDestination;

use super::*;
use crate::security_events::departed::departed_destination_notice;
use crate::security_events::destinations::{
    self, ApprovedDestinations, SecurityDeliveryAttempt, SecurityDestinationId,
    SecurityEventDelivery,
};

/// Most destinations sent to at once: few enough for a small machine, enough
/// that some that never answer do not hold up the others.
const SECURITY_SEND_CONCURRENCY: usize = 8;

/// Longest one destination may take to accept a security notification once
/// its turn comes. It holds whatever limits the provider has of its own, and
/// three attempts of it stay within the time the dispatcher gives one event.
const SECURITY_DESTINATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Longest the last notice through Temps Cloud holds up the change that
/// switches it off.
const LAST_CLOUD_NOTICE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// What became of one send.
enum Sent {
    Accepted,
    Refused,
    TimedOut,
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
        approved.temps_cloud &= self.cloud_notifications_enabled();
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
        let enabled = self.cloud_notifications_enabled();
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

    async fn send_to_provider(
        &self,
        provider: &notification_providers::Model,
        notification: &Notification,
    ) -> Result<()> {
        self.load_provider(provider).await?.send(notification).await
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
                    return (id, Sent::Refused);
                };
                let send = async {
                    match (provider, cloud) {
                        (Some(provider), _) => self.send_to_provider(provider, notification).await,
                        (None, Some(cloud)) => cloud.send(notification).await,
                        // Never listed without its sender.
                        (None, None) => Ok(()),
                    }
                };
                match tokio::time::timeout(within, send).await {
                    Ok(Ok(())) => (id, Sent::Accepted),
                    Ok(Err(error)) => {
                        warn!(
                            destination = %id,
                            error = %error,
                            "a destination did not accept a security notification"
                        );
                        (id, Sent::Refused)
                    }
                    Err(_) => {
                        warn!(
                            destination = %id,
                            timeout_secs = within.as_secs(),
                            "a destination did not accept a security notification in time"
                        );
                        (id, Sent::TimedOut)
                    }
                }
            }))
            .await;
        let mut attempt = SecurityDeliveryAttempt::default();
        for (id, sent) in sent {
            match sent {
                Sent::Accepted => attempt.accepted.push(id),
                Sent::Refused => attempt.refused.push(id),
                Sent::TimedOut => attempt.timed_out.push(id),
            }
        }
        Ok(attempt)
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
        match self.approved_destinations().await {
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
        if let Some(notice) =
            departed_destination_notice(operation, actor, &[], ip_address, Utc::now())
        {
            self.tell_temps_cloud_departed(&notice, LAST_CLOUD_NOTICE_TIMEOUT)
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::tests::{refused_smtp_port, start_recording_smtp_server};
    use sea_orm::MockDatabase;
    use temps_entities::security_notification_destinations;

    fn approval(id: i32, provider_id: Option<i32>) -> security_notification_destinations::Model {
        security_notification_destinations::Model {
            id,
            provider_id,
            approved_by: Some(1),
            approved_at: Utc::now(),
        }
    }

    fn email_provider(
        encryption: &temps_core::EncryptionService,
        id: i32,
        port: u16,
        recipient: &str,
    ) -> notification_providers::Model {
        let now = Utc::now();
        let config = serde_json::json!({
            "smtp_host": "127.0.0.1",
            "smtp_port": port,
            "username": null,
            "password": null,
            "from_address": "temps@example.test",
            "from_name": null,
            "to_addresses": [recipient],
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
        let providers = vec![
            email_provider(&encryption, 1, port, "ops@example.test"),
            email_provider(&encryption, 2, dead_port, "audit@example.test"),
        ];
        let approvals = vec![approval(1, Some(1)), approval(2, Some(2))];
        let no_roles = Vec::<roles::Model>::new;
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approvals.clone()])
            .append_query_results([providers.clone()])
            // Every email provider also looks up the administrators.
            .append_query_results([no_roles(), no_roles()])
            .append_query_results([approvals])
            .append_query_results([providers])
            .append_query_results([no_roles()]);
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
        let approvals: Vec<_> = (1..=4).map(|id| approval(id, Some(id))).collect();
        let db = MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([approvals])
            .append_query_results([providers])
            .append_query_results(vec![Vec::<roles::Model>::new(); 4]);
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
