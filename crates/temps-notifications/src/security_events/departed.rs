// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Telling a destination that a change took it away.
//!
//! A change to who receives security notifications is reported to the
//! destinations as they are after it. One the change removed (a deleted or
//! disabled provider, an approval withdrawn) or redirected (a provider given
//! a new address) would never hear of it, and with no other destination
//! nobody would. So the service making such a change first snapshots the
//! destinations
//! ([`crate::services::NotificationService::snapshot_destinations`]), and
//! once the change succeeded it sends each one the change took away the
//! notice built here, with the configuration it had before
//! ([`crate::services::NotificationService::departed_since`] and
//! [`crate::services::NotificationService::tell_departed`]).
//!
//! Temps Cloud cannot be told afterwards: the link it would be told through
//! is gone. It is told before the change ([`leaving_cloud_notice`]), which
//! may still fail, so that notice says what was asked and not what happened.

use chrono::{DateTime, Utc};
use temps_core::security_events::{
    describe_account, security_operation, SecurityEventRule, SecurityEventSeverity,
    CLOUD_CONNECTED_OPERATION, CLOUD_DISCONNECTED_OPERATION, CLOUD_FEATURES_OPERATION,
    NOTIFICATION_CHANNELS_RULE_KEY, NOTIFICATION_SETTINGS_RULE_KEY,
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
    push_origin(&mut lines, ip_address, when);
    lines.push(
        "Security events from just before it may not have been sent here; the audit log has them. The administrators are told of this change through the destinations that still receive security notifications."
            .to_string(),
    );
    Some(notice(rule, rule.label, operation_type, lines, when))
}

/// The notice for Temps Cloud, sent before `operation_type` is carried out.
/// `None` for an operation that does not take security notifications away
/// from it.
pub fn leaving_cloud_notice(
    operation_type: &str,
    who: &str,
    ip_address: Option<&str>,
    when: DateTime<Utc>,
) -> Option<Notification> {
    let asked = match operation_type {
        CLOUD_FEATURES_OPERATION => "asked to switch Temps Cloud notifications off",
        CLOUD_CONNECTED_OPERATION => {
            "asked to link this instance to Temps Cloud again, perhaps to another account"
        }
        CLOUD_DISCONNECTED_OPERATION => "asked to disconnect this instance from Temps Cloud",
        _ => return None,
    };
    let (rule, _) = security_operation(operation_type)?;
    let mut lines = vec![
        "This Temps Cloud account may stop receiving security notifications.".to_string(),
        String::new(),
        format!("{who} {asked}."),
        String::new(),
    ];
    push_origin(&mut lines, ip_address, when);
    lines.push(
        "This was sent before the change, because nothing can be sent here after it. If the change fails, nothing changes here."
            .to_string(),
    );
    Some(notice(
        rule,
        "Temps Cloud may stop receiving security notifications",
        operation_type,
        lines,
        when,
    ))
}

fn push_origin(lines: &mut Vec<String>, ip_address: Option<&str>, when: DateTime<Utc>) {
    if let Some(ip_address) = ip_address {
        lines.push(format!("From: {}", describe_origin(ip_address, None)));
    }
    lines.push(format!(
        "When: {}",
        when.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    ));
}

fn notice(
    rule: &SecurityEventRule,
    title: &str,
    operation_type: &str,
    lines: Vec<String>,
    when: DateTime<Utc>,
) -> Notification {
    let severity = match rule.severity {
        SecurityEventSeverity::Warning => NotificationSeverity::Warning,
        SecurityEventSeverity::Critical => NotificationSeverity::Critical,
    };
    let mut notification = Notification::new(title, lines.join("\n"))
        .with_severity(severity)
        .with_priority(NotificationPriority::Critical)
        .with_metadata("event_kind", rule.key)
        .with_metadata("resource_type", "security_event")
        .with_metadata("audit_operation", operation_type);
    notification.notification_type = NotificationType::Alert;
    notification.timestamp = when;
    notification.bypass_throttling = true;
    notification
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
             Security events from just before it may not have been sent here; the audit log has them. The administrators are told of this change through the destinations that still receive security notifications."
        );
        assert_eq!(notice.severity, Some(NotificationSeverity::Critical));
        assert!(matches!(notice.priority, NotificationPriority::Critical));
        assert_eq!(
            notice.metadata.get("event_kind").map(String::as_str),
            Some(NOTIFICATION_CHANNELS_RULE_KEY)
        );
    }

    /// It is sent before the change, which can still fail.
    #[test]
    fn the_notice_for_temps_cloud_says_what_was_asked_not_what_happened() {
        for (operation, asked) in [
            (
                CLOUD_FEATURES_OPERATION,
                "Ada asked to switch Temps Cloud notifications off.",
            ),
            (
                CLOUD_CONNECTED_OPERATION,
                "Ada asked to link this instance to Temps Cloud again, perhaps to another account.",
            ),
            (
                CLOUD_DISCONNECTED_OPERATION,
                "Ada asked to disconnect this instance from Temps Cloud.",
            ),
        ] {
            let notice =
                leaving_cloud_notice(operation, "Ada", Some("203.0.113.9"), Utc::now()).unwrap();
            assert!(notice.message.contains(asked), "{}", notice.message);
            assert!(notice.message.contains("If the change fails"));
            assert!(!notice.message.contains("no longer receives"));
            assert_eq!(notice.severity, Some(NotificationSeverity::Critical));
        }
        assert!(
            leaving_cloud_notice("NOTIFICATION_PROVIDER_DELETED", "Ada", None, Utc::now())
                .is_none()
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
