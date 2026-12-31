// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an administrator is shown about security notifications: which are
//! sent, who receives them, and what is missing when nobody would.

use std::sync::Arc;

use super::changes::log_operational;
use super::destinations::SecurityDestinationId;
use super::error::SecurityNotificationSettingsError;
use super::settings::{SecurityNotificationSetting, SecurityNotificationSettingsService};
use crate::services::{NotificationService, SecurityDestination};

/// Why no approved destination would receive a security notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryGap {
    pub reason: &'static str,
    /// Console path that fixes it.
    pub setup_path: &'static str,
}

/// The security notifications and their destinations.
#[derive(Debug, Clone)]
pub struct SecurityNotificationOverview {
    pub events: Vec<SecurityNotificationSetting>,
    pub destinations: Vec<SecurityDestination>,
    /// `None` when an approved destination would receive them.
    pub gap: Option<DeliveryGap>,
}

/// Reads the security notification settings together with the destinations.
pub struct SecurityNotificationOverviewService {
    settings: Arc<SecurityNotificationSettingsService>,
    notifications: Arc<NotificationService>,
}

impl SecurityNotificationOverviewService {
    pub fn new(
        settings: Arc<SecurityNotificationSettingsService>,
        notifications: Arc<NotificationService>,
    ) -> Self {
        Self {
            settings,
            notifications,
        }
    }

    pub async fn load(
        &self,
    ) -> Result<SecurityNotificationOverview, SecurityNotificationSettingsError> {
        self.read()
            .await
            .inspect_err(|error| log_operational(error, None))
    }

    async fn read(
        &self,
    ) -> Result<SecurityNotificationOverview, SecurityNotificationSettingsError> {
        let events = self.settings.list().await?;
        let destinations = self.notifications.security_destinations().await.map_err(
            SecurityNotificationSettingsError::database("load the destinations of"),
        )?;
        Ok(SecurityNotificationOverview {
            gap: delivery_gap(&destinations),
            events,
            destinations,
        })
    }
}

/// What keeps every one of `destinations` from receiving a security
/// notification. `None` when one would.
fn delivery_gap(destinations: &[SecurityDestination]) -> Option<DeliveryGap> {
    const SECURITY_TAB: &str = "/settings/notifications?tab=security";
    const PROVIDERS: &str = "/settings/notifications";
    const TEMPS_CLOUD: &str = "/settings/cloud";
    if destinations
        .iter()
        .any(|destination| destination.approved && destination.enabled)
    {
        return None;
    }
    Some(if destinations.is_empty() {
        DeliveryGap {
            reason: "No notification provider is configured",
            setup_path: "/settings/notifications/new",
        }
    } else if destinations.iter().any(|destination| destination.approved) {
        DeliveryGap {
            reason:
                "Every destination approved for security notifications is disabled or not connected",
            // Approving another one helps only when that one can be sent to.
            setup_path: if destinations.iter().any(|destination| destination.enabled) {
                SECURITY_TAB
            } else if destinations.iter().any(|destination| {
                destination.approved && destination.id != SecurityDestinationId::TempsCloud
            }) {
                PROVIDERS
            } else {
                TEMPS_CLOUD
            },
        }
    } else {
        DeliveryGap {
            reason: "No destination is approved to receive security notifications",
            setup_path: SECURITY_TAB,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The link leads to what would help: enabling the approved provider,
    /// connecting Temps Cloud, or approving a destination that can be sent to.
    #[test]
    fn the_gap_links_to_the_page_that_closes_it() {
        let destination =
            |provider_id: Option<i32>, enabled: bool, approved: bool| SecurityDestination {
                id: provider_id.map_or(
                    SecurityDestinationId::TempsCloud,
                    SecurityDestinationId::Provider,
                ),
                name: "A destination".to_string(),
                destination_type: "email".to_string(),
                enabled,
                approved,
            };
        const SECURITY_TAB: &str = "/settings/notifications?tab=security";
        for (destinations, setup_path) in [
            (vec![], Some("/settings/notifications/new")),
            (vec![destination(Some(1), true, false)], Some(SECURITY_TAB)),
            (
                vec![destination(Some(1), false, true)],
                Some("/settings/notifications"),
            ),
            (
                vec![destination(None, false, true)],
                Some("/settings/cloud"),
            ),
            (
                vec![
                    destination(Some(1), false, true),
                    destination(Some(2), true, false),
                ],
                Some(SECURITY_TAB),
            ),
            (
                vec![
                    destination(Some(1), false, true),
                    destination(None, true, true),
                ],
                None,
            ),
        ] {
            assert_eq!(
                delivery_gap(&destinations).map(|gap| gap.setup_path),
                setup_path
            );
        }
    }
}
