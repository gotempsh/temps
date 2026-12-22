// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Telling a destination that a change took it away.
//!
//! A change to who receives security notifications is reported to the
//! destinations as they are after it. One the change removed (a deleted or
//! disabled provider, an approval withdrawn) or redirected (a provider given
//! a new address) would never hear of it, and with no other destination
//! nobody would. So before such a change the handler snapshots the
//! destinations
//! ([`crate::services::NotificationService::snapshot_destinations`]), and
//! once the change succeeded it sends each one the change took away the
//! notice built here, with the configuration it had before
//! ([`crate::services::NotificationService::departed_since`] and
//! [`crate::services::NotificationService::tell_departed`]).

use chrono::{DateTime, Utc};
use temps_core::security_events::{
    describe_account, security_operation, SecurityEventSeverity, NOTIFICATION_CHANNELS_RULE_KEY,
    NOTIFICATION_SETTINGS_RULE_KEY,
};
use temps_entities::users;

use super::networks::describe_origin;
use crate::types::{Notification, NotificationPriority, NotificationSeverity, NotificationType};

/// How a notice names the account that made the change.
pub fn actor_name(actor: Option<&users::Model>) -> String {
    match actor {
        Some(user) => describe_account(user.id, &user.name, &user.email),
        None => "A caller without a user account".to_string(),
    }
}

/// The notice for a destination that `operation_type` (a change to an approved
/// provider, or to the settings that approve them) took away. `values` names
/// the audit payload fields the operation's rule shows (`provider_id`,
/// `destinations_removed`); the rule's own labels are used, in its order.
/// `None` when the operation is neither.
///
/// `who` is the account as [`actor_name`] gives it. The message opens with
/// fixed text, never with the actor's name: an email
/// provider sends a message that starts like an HTML document as raw HTML.
pub fn departed_destination_notice(
    operation_type: &str,
    who: &str,
    values: &[(&str, String)],
    ip_address: Option<&str>,
    when: DateTime<Utc>,
) -> Option<Notification> {
    let (rule, operation) = security_operation(operation_type)?;
    if ![
        NOTIFICATION_CHANNELS_RULE_KEY,
        NOTIFICATION_SETTINGS_RULE_KEY,
    ]
    .contains(&rule.key)
    {
        return None;
    }
    let mut lines = vec![
        "This destination no longer receives security notifications after this change.".to_string(),
        String::new(),
        format!("{who} {}.", operation.action),
        String::new(),
    ];
    for detail in rule.details {
        if let Some((_, value)) = values.iter().find(|(field, _)| *field == detail.field) {
            lines.push(format!("{}: {value}", detail.label));
        }
    }
    if let Some(ip_address) = ip_address {
        lines.push(format!("From: {}", describe_origin(ip_address, None)));
    }
    lines.push(format!(
        "When: {}",
        when.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    ));
    lines.push(
        "The administrators are told of this change through the destinations that still receive security notifications."
            .to_string(),
    );

    let severity = match rule.severity {
        SecurityEventSeverity::Warning => NotificationSeverity::Warning,
        SecurityEventSeverity::Critical => NotificationSeverity::Critical,
    };
    let mut notification = Notification::new(rule.label, lines.join("\n"))
        .with_severity(severity)
        .with_priority(NotificationPriority::Critical)
        .with_metadata("event_kind", rule.key)
        .with_metadata("resource_type", "security_event")
        .with_metadata("audit_operation", operation_type);
    notification.notification_type = NotificationType::Alert;
    notification.timestamp = when;
    notification.bypass_throttling = true;
    Some(notification)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(name: &str, email: &str) -> users::Model {
        let now = Utc::now();
        users::Model {
            id: 7,
            name: name.to_string(),
            email: email.to_string(),
            password_hash: None,
            email_verified: true,
            email_verification_token: None,
            email_verification_expires: None,
            password_reset_token: None,
            password_reset_expires: None,
            must_change_password: false,
            deleted_at: None,
            mfa_secret: None,
            mfa_enabled: false,
            mfa_recovery_codes: None,
            oidc_subject: None,
            oidc_provider_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn the_notice_says_who_changed_what_and_that_this_destination_is_dropped() {
        let when = DateTime::parse_from_rfc3339("2026-12-20T06:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let notice = departed_destination_notice(
            "NOTIFICATION_PROVIDER_DELETED",
            &actor_name(Some(&user("Ada", "ada@example.test"))),
            &[("provider_id", "6".to_string())],
            Some("203.0.113.9"),
            when,
        )
        .unwrap();

        assert_eq!(
            notice.title,
            "Security notification destination changed or removed"
        );
        assert_eq!(
            notice.message,
            "This destination no longer receives security notifications after this change.\n\n\
             Ada <ada@example.test> deleted a notification provider that received security notifications.\n\n\
             Provider ID: 6\n\
             From: 203.0.113.9\n\
             When: 2026-12-20T06:00:00Z\n\
             The administrators are told of this change through the destinations that still receive security notifications."
        );
        assert_eq!(notice.severity, Some(NotificationSeverity::Critical));
        assert!(matches!(notice.priority, NotificationPriority::Critical));
        assert_eq!(
            notice.metadata.get("event_kind").map(String::as_str),
            Some(NOTIFICATION_CHANNELS_RULE_KEY)
        );
    }

    #[test]
    fn a_name_that_looks_like_html_cannot_open_the_message() {
        let notice = departed_destination_notice(
            "NOTIFICATION_PROVIDER_UPDATED",
            &actor_name(Some(&user("<html>", ""))),
            &[
                ("provider_id", "2".to_string()),
                ("provider_type", "email".to_string()),
            ],
            None,
            Utc::now(),
        )
        .unwrap();

        assert!(notice.message.starts_with("This destination"));
        assert!(notice.message.contains(
            "<html> changed a notification provider that receives security notifications.\n\nProvider ID: 2\nProvider type: email"
        ));
    }

    #[test]
    fn withdrawing_an_approval_has_a_notice_naming_the_destination() {
        let notice = departed_destination_notice(
            "SECURITY_NOTIFICATION_SETTINGS_UPDATED",
            &actor_name(None),
            &[(
                "destinations_removed",
                "On-call (slack, provider:3)".to_string(),
            )],
            None,
            Utc::now(),
        )
        .unwrap();

        assert!(notice
            .message
            .contains("Destinations removed: On-call (slack, provider:3)"));
    }

    #[test]
    fn only_a_change_to_who_receives_security_notifications_has_a_notice() {
        for operation in ["NOTIFICATION_ROUTE_DELETED", "ROLE_ASSIGNED"] {
            assert!(
                departed_destination_notice(operation, "Ada", &[], None, Utc::now()).is_none(),
                "{operation}"
            );
        }
    }
}
