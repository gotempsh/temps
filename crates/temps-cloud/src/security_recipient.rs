// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The linked Temps Cloud account as a recipient of security notifications:
//! whether it receives them, whether a change of the switches decides that,
//! and the notice it gets before a change takes them away.

use std::sync::Arc;

use temps_cloud_client::CloudFeatureSwitches;
use temps_core::security_events::{describe_account, CloudSecurityDestination};

/// Decides whether the linked Temps Cloud account receives security
/// notifications.
#[derive(Clone)]
pub struct CloudSecurityRecipient {
    destination: Arc<dyn CloudSecurityDestination>,
}

impl CloudSecurityRecipient {
    pub fn new(destination: Arc<dyn CloudSecurityDestination>) -> Self {
        Self { destination }
    }

    /// Whether a linked account with `switches` receives them: its
    /// notifications are on and an administrator approved it.
    pub async fn receives(&self, switches: CloudFeatureSwitches) -> bool {
        switches.notifications && self.destination.is_approved().await
    }

    /// Whether going from `previous` to `current` starts or ends that.
    pub async fn is_decided_by(
        &self,
        previous: CloudFeatureSwitches,
        current: CloudFeatureSwitches,
    ) -> bool {
        previous.notifications != current.notifications && self.destination.is_approved().await
    }

    /// Tell Temps Cloud, through the link as it is now, that `operation` takes
    /// security notifications away from it: afterwards nothing can be sent
    /// there. [`crate::CloudService`] runs it under its lock, so that no other
    /// change turns them on in between. The destination does nothing when
    /// Cloud does not receive them.
    ///
    /// `account` is the name and email address of user `user_id`, who asked
    /// for it, when the request is a user's own.
    pub async fn tell_before_leaving(
        &self,
        operation: &'static str,
        user_id: i32,
        account: Option<(&str, &str)>,
        ip_address: &str,
    ) {
        let (name, email) = account.unwrap_or_default();
        let actor = describe_account(user_id, name, email);
        self.destination
            .tell_before_leaving(operation, &actor, Some(ip_address))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use temps_core::security_events::CLOUD_DISCONNECTED_OPERATION;

    struct Destination {
        approved: bool,
        told: Mutex<Vec<(&'static str, String, Option<String>)>>,
    }

    #[async_trait::async_trait]
    impl CloudSecurityDestination for Destination {
        async fn is_approved(&self) -> bool {
            self.approved
        }

        async fn tell_before_leaving(
            &self,
            operation: &'static str,
            actor: &str,
            ip_address: Option<&str>,
        ) {
            self.told.lock().expect("not poisoned").push((
                operation,
                actor.to_string(),
                ip_address.map(str::to_string),
            ));
        }
    }

    fn recipient(approved: bool) -> (CloudSecurityRecipient, Arc<Destination>) {
        let destination = Arc::new(Destination {
            approved,
            told: Mutex::new(Vec::new()),
        });
        (
            CloudSecurityRecipient::new(destination.clone()),
            destination,
        )
    }

    fn notifications(on: bool) -> CloudFeatureSwitches {
        CloudFeatureSwitches {
            notifications: on,
            ..CloudFeatureSwitches::default()
        }
    }

    #[tokio::test]
    async fn a_linked_account_receives_them_only_when_switched_on_and_approved() {
        for (on, approved) in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(
                recipient(approved).0.receives(notifications(on)).await,
                on && approved,
                "on: {on}, approved: {approved}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_notifications_switch_of_an_approved_account_decides_it() {
        for (before, after, approved, decided) in [
            (true, false, true, true),
            (false, true, true, true),
            (true, true, true, false),
            (true, false, false, false),
        ] {
            assert_eq!(
                recipient(approved)
                    .0
                    .is_decided_by(notifications(before), notifications(after))
                    .await,
                decided,
                "{before} to {after}, approved: {approved}"
            );
        }
    }

    #[tokio::test]
    async fn the_last_notice_names_who_asked_for_the_change() {
        let (recipient, destination) = recipient(true);
        for account in [Some(("Ada", "ada@example.test")), None] {
            recipient
                .tell_before_leaving(CLOUD_DISCONNECTED_OPERATION, 7, account, "203.0.113.9")
                .await;
        }
        let from = Some("203.0.113.9".to_string());
        assert_eq!(
            *destination.told.lock().expect("not poisoned"),
            [
                (
                    CLOUD_DISCONNECTED_OPERATION,
                    "Ada <ada@example.test>".to_string(),
                    from.clone()
                ),
                (CLOUD_DISCONNECTED_OPERATION, "User #7".to_string(), from),
            ]
        );
    }
}
