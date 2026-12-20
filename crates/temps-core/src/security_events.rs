// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audited writes that raise a security notification.
//!
//! [`SECURITY_EVENT_RULES`] is the whole list: an audit operation type is a
//! security event when a rule names it, and only then. A crate that adds an
//! audit event which administrators should hear about adds its operation type
//! to a rule here (or a rule of its own); nothing else changes, because the
//! audit writer offers every listed operation to the notifier and the
//! notifier renders what the rule declares.
//!
//! A notification is built only from the fields a rule lists in `details`,
//! never from the whole audit payload, so a field added to an audit event
//! later does not reach a notification until someone lists it.

use serde_json::Value;

/// Role names that make a user or an API key an administrator of the
/// instance.
pub const ADMINISTRATOR_ROLES: &[&str] = &["admin", "platform_admin"];

/// Permissions that make a holder an administrator in effect: they
/// administer the instance or let it give anyone an administrator role. A key
/// given one through a custom permission list is reported like a key given
/// the role. Other permissions only administrators hold are not listed: they
/// widen what a key reaches without making it an administrator. `temps-authz`
/// checks that only [`ADMINISTRATOR_ROLES`] hold these.
pub const ADMINISTRATOR_PERMISSIONS: &[&str] = &["system:admin", "users:manage"];

/// Longest rendered value of one detail, in characters. A longer value is cut
/// and ends with an ellipsis.
pub const MAX_DETAIL_CHARS: usize = 240;

/// Notification severity a rule is sent at. Routes select providers by
/// severity, so this decides which routes carry the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SecurityEventSeverity {
    /// Worth knowing about soon.
    Warning,
    /// A change to who administers the instance or to what it trusts.
    Critical,
}

impl SecurityEventSeverity {
    /// The severity name notification routes use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

/// One audit operation type a rule reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityOperation {
    /// The audit operation type, exactly as `AuditOperation::operation_type`
    /// returns it.
    pub audit_operation: &'static str,
    /// What the actor did, completing the sentence "<actor> ...".
    pub action: &'static str,
}

/// Which audit rows of a rule's operations count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityEventCondition {
    /// Every row.
    Always,
    /// Rows where one of `fields` names a role in [`ADMINISTRATOR_ROLES`]. A
    /// field may hold one role or a list of them.
    AdministratorRole { fields: &'static [&'static str] },
    /// Rows where one of `role_fields` names a role in
    /// [`ADMINISTRATOR_ROLES`], or one of `permission_fields` lists a
    /// permission in [`ADMINISTRATOR_PERMISSIONS`].
    AdministratorAccess {
        role_fields: &'static [&'static str],
        permission_fields: &'static [&'static str],
    },
    /// Rows where the user in `target_field` is not the actor.
    AnotherUser { target_field: &'static str },
    /// Sign-ins by an administrator from a network not remembered for that
    /// account. The payload cannot tell; the notifier decides.
    NewSignInNetwork,
}

/// One field of the audit payload shown in the notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityEventDetail {
    pub label: &'static str,
    /// Top-level field of the audit payload, or a dotted path into it.
    pub field: &'static str,
}

/// One kind of security notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityEventRule {
    /// Stable identifier: stored in settings and returned by the API.
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub severity: SecurityEventSeverity,
    pub operations: &'static [SecurityOperation],
    pub condition: SecurityEventCondition,
    pub details: &'static [SecurityEventDetail],
    /// Whether administrators may turn the notification off. The ones that
    /// report changes to these settings and to the notification channels may
    /// not, so silencing another notification is itself always announced.
    pub can_be_turned_off: bool,
}

const fn op(audit_operation: &'static str, action: &'static str) -> SecurityOperation {
    SecurityOperation {
        audit_operation,
        action,
    }
}

const fn detail(label: &'static str, field: &'static str) -> SecurityEventDetail {
    SecurityEventDetail { label, field }
}

/// Key of the rule that reports changes to the security notification
/// settings themselves.
pub const NOTIFICATION_SETTINGS_RULE_KEY: &str = "security_notification_settings_changed";

/// Key of the rule that reports a notification provider or route being
/// changed or removed: the other way to stop security notifications from
/// reaching someone, so it cannot be turned off either.
pub const NOTIFICATION_CHANNELS_RULE_KEY: &str = "notification_channels_changed";

/// Audit operation recorded when the security notification settings change.
pub const NOTIFICATION_SETTINGS_OPERATION: &str = "SECURITY_NOTIFICATION_SETTINGS_UPDATED";

/// Audit operation recorded when a security-relevant instance setting
/// changes value.
pub const SECURITY_SETTINGS_OPERATION: &str = "SECURITY_SETTINGS_UPDATED";

/// Audit operation recorded when a worker node registers with the control
/// plane.
pub const NODE_REGISTERED_OPERATION: &str = "NODE_REGISTERED";

/// Audit operation of a sign-in that needed no second factor (or reached a
/// pending step such as a required password change).
pub const SIGN_IN_OPERATION: &str = "LOGIN_SUCCESS";

/// Audit operation of a sign-in completed with a second factor. A sign-in
/// that asks for one is recorded under this operation and not under
/// [`SIGN_IN_OPERATION`].
pub const SECOND_FACTOR_SIGN_IN_OPERATION: &str = "MFA_VERIFIED";

/// Every security notification, in the order settings show them.
pub const SECURITY_EVENT_RULES: &[SecurityEventRule] = &[
    SecurityEventRule {
        key: "administrator_granted",
        label: "Administrator created or promoted",
        description: "A user is created with an administrator role, or an existing user is given one.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op("USER_CREATED", "created a user with an administrator role"),
            op("ROLE_ASSIGNED", "gave a user an administrator role"),
        ],
        condition: SecurityEventCondition::AdministratorRole {
            fields: &["assigned_roles", "role"],
        },
        details: &[
            detail("User", "username"),
            detail("User ID", "target_user_id"),
            detail("Roles", "assigned_roles"),
            detail("Role", "role"),
            detail("Granted through", "source"),
            detail("Sign-in provider", "provider_name"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "administrator_api_key_created",
        label: "Administrator API key created",
        description: "An API key is created with an administrator role, or with \
                      the system:admin or users:manage permission, which let it \
                      administer the instance or give anyone an administrator role.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op(
            "API_KEY_CREATED",
            "created an API key with administrator access",
        )],
        condition: SecurityEventCondition::AdministratorAccess {
            role_fields: &["role_type"],
            permission_fields: &["permissions"],
        },
        details: &[
            detail("API key", "api_key_name"),
            detail("API key ID", "api_key_id"),
            detail("Role", "role_type"),
            detail("Permissions", "permissions"),
            detail("Owner user ID", "owner_user_id"),
            detail("Project ID", "project_id"),
            detail("Environment ID", "environment_id"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "worker_node_enrolled",
        label: "Worker node enrolled or paired",
        description: "A worker node registers with the control plane, or a pairing for one is created.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op(NODE_REGISTERED_OPERATION, "registered a worker node"),
            op("NODE_PAIRING_CREATED", "started pairing a worker node"),
        ],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Node", "name"),
            detail("Node ID", "node_id"),
            detail("Role", "role"),
            detail("Node address", "address"),
            detail("Pairing ID", "pairing_id"),
            detail("Node endpoint", "node_endpoint"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "single_sign_on_changed",
        label: "Single sign-on changed",
        description: "An OIDC provider or one of its role mappings is created, changed or deleted.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op("OIDC_PROVIDER_CREATED", "created an OIDC provider"),
            op("OIDC_PROVIDER_UPDATED", "changed an OIDC provider"),
            op("OIDC_PROVIDER_DELETED", "deleted an OIDC provider"),
            op("OIDC_ROLE_MAPPING_CREATED", "created an OIDC role mapping"),
            op("OIDC_ROLE_MAPPING_DELETED", "deleted an OIDC role mapping"),
        ],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Provider", "name"),
            detail("Provider ID", "provider_id"),
            detail("Issuer", "issuer_url"),
            detail("Changed fields", "fields_changed"),
            detail("Enabled", "enabled"),
            detail("Creates accounts on first sign-in", "jit_provisioning"),
            detail("Accepts unverified email", "trust_idp_email"),
            detail("Mapping ID", "mapping_id"),
            detail("Identity provider group", "idp_group"),
            detail("Mapped role", "role"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "compose_security_policy_changed",
        label: "Compose security policy changed",
        description: "A project's Compose security policy is changed.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op(
            "project.compose_security.updated",
            "changed a project's Compose security policy",
        )],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Project ID", "project_id"),
            detail("Previous policy", "previous"),
            detail("New policy", "policy"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "mfa_reset_by_administrator",
        label: "Second factor removed by someone else",
        description: "An administrator removes another user's second factor.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op("ADMIN_MFA_RESET", "removed another user's second factor")],
        condition: SecurityEventCondition::AnotherUser {
            target_field: "target_user_id",
        },
        details: &[
            detail("User", "username"),
            detail("User ID", "target_user_id"),
            detail("Sessions ended", "sessions_revoked"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "security_settings_changed",
        label: "Security settings changed",
        description: "Second-factor enforcement for administrators, mutual TLS for worker nodes or the legacy shared node token is changed.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op(
            SECURITY_SETTINGS_OPERATION,
            "changed the instance's security settings",
        )],
        condition: SecurityEventCondition::Always,
        details: &[detail("Changes", "changes")],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "administrator_new_network_sign_in",
        label: "Administrator sign-in from a new network",
        description: "An administrator signs in from a network not seen for that account before.",
        severity: SecurityEventSeverity::Warning,
        operations: &[
            op(
                SIGN_IN_OPERATION,
                "signed in from a network not seen for this account before",
            ),
            op(
                SECOND_FACTOR_SIGN_IN_OPERATION,
                "signed in with a second factor from a network not seen for this account before",
            ),
        ],
        condition: SecurityEventCondition::NewSignInNetwork,
        details: &[detail("Sign-in method", "login_method")],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: NOTIFICATION_SETTINGS_RULE_KEY,
        label: "Security notifications changed",
        description: "A security notification is turned on or off. Always sent.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op(
            NOTIFICATION_SETTINGS_OPERATION,
            "changed which security notifications are sent",
        )],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Turned off", "turned_off"),
            detail("Turned on", "turned_on"),
        ],
        can_be_turned_off: false,
    },
    SecurityEventRule {
        key: NOTIFICATION_CHANNELS_RULE_KEY,
        label: "Notification channel changed or removed",
        description: "A notification provider or route is changed or deleted. Always sent.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op("NOTIFICATION_PROVIDER_UPDATED", "changed a notification provider"),
            op("NOTIFICATION_PROVIDER_DELETED", "deleted a notification provider"),
            op("NOTIFICATION_ROUTE_UPDATED", "changed a notification route"),
            op("NOTIFICATION_ROUTE_DELETED", "deleted a notification route"),
        ],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Provider ID", "provider_id"),
            detail("Provider type", "provider_type"),
            detail("Route ID", "route_id"),
        ],
        can_be_turned_off: false,
    },
];

/// The rule with `key`, if one exists.
pub fn security_event_rule(key: &str) -> Option<&'static SecurityEventRule> {
    SECURITY_EVENT_RULES.iter().find(|rule| rule.key == key)
}

/// The rule and operation entry for an audit operation type, if a rule lists
/// it.
pub fn security_operation(
    operation_type: &str,
) -> Option<(&'static SecurityEventRule, &'static SecurityOperation)> {
    SECURITY_EVENT_RULES.iter().find_map(|rule| {
        rule.operations
            .iter()
            .find(|operation| operation.audit_operation == operation_type)
            .map(|operation| (rule, operation))
    })
}

/// Whether any rule lists `operation_type`. The audit writer asks this before
/// it copies anything, so it is a scan of a short constant list and allocates
/// nothing.
pub fn is_security_operation(operation_type: &str) -> bool {
    security_operation(operation_type).is_some()
}

/// An audit row that a rule's operation and payload condition accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityEventMatch {
    pub rule: &'static SecurityEventRule,
    pub operation: &'static SecurityOperation,
    /// The rule's details present in the payload, in the rule's order.
    pub details: Vec<(&'static str, String)>,
}

/// Why an audit row could not be classified.
#[derive(Debug, thiserror::Error)]
pub enum SecurityEventClassifyError {
    #[error("audit payload of {operation_type} is not valid JSON: {source}")]
    InvalidPayload {
        operation_type: String,
        #[source]
        source: serde_json::Error,
    },
}

/// Match one audit row against the rules.
///
/// `None` when no rule lists the operation, or the rule's condition rejects
/// this row (a user created without an administrator role, say). A
/// [`SecurityEventCondition::NewSignInNetwork`] rule always matches here:
/// whether the network is new is not in the payload.
pub fn classify_security_event(
    operation_type: &str,
    actor_user_id: Option<i32>,
    payload: &str,
) -> Result<Option<SecurityEventMatch>, SecurityEventClassifyError> {
    let Some((rule, operation)) = security_operation(operation_type) else {
        return Ok(None);
    };
    let payload: Value = serde_json::from_str(payload).map_err(|source| {
        SecurityEventClassifyError::InvalidPayload {
            operation_type: operation_type.to_string(),
            source,
        }
    })?;
    let accepted = match rule.condition {
        SecurityEventCondition::Always | SecurityEventCondition::NewSignInNetwork => true,
        SecurityEventCondition::AdministratorRole { fields } => fields
            .iter()
            .filter_map(|field| lookup(&payload, field))
            .any(names_administrator_role),
        SecurityEventCondition::AdministratorAccess {
            role_fields,
            permission_fields,
        } => {
            role_fields
                .iter()
                .filter_map(|field| lookup(&payload, field))
                .any(names_administrator_role)
                || permission_fields
                    .iter()
                    .filter_map(|field| lookup(&payload, field))
                    .any(lists_administrator_permission)
        }
        SecurityEventCondition::AnotherUser { target_field } => {
            match lookup(&payload, target_field).and_then(Value::as_i64) {
                Some(target) => actor_user_id.map(i64::from) != Some(target),
                // A row that names no target cannot be shown to be the
                // actor's own, so it is reported.
                None => true,
            }
        }
    };
    if !accepted {
        return Ok(None);
    }
    let details = rule
        .details
        .iter()
        .filter_map(|detail| {
            lookup(&payload, detail.field)
                .and_then(render_value)
                .map(|value| (detail.label, value))
        })
        .collect();
    Ok(Some(SecurityEventMatch {
        rule,
        operation,
        details,
    }))
}

fn lookup<'a>(payload: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(payload, |value, segment| value.get(segment))
}

fn names_administrator_role(value: &Value) -> bool {
    match value {
        Value::String(role) => ADMINISTRATOR_ROLES.contains(&role.as_str()),
        Value::Array(roles) => roles.iter().any(names_administrator_role),
        _ => false,
    }
}

fn lists_administrator_permission(value: &Value) -> bool {
    match value {
        Value::String(permission) => ADMINISTRATOR_PERMISSIONS.contains(&permission.as_str()),
        Value::Array(permissions) => permissions.iter().any(lists_administrator_permission),
        _ => false,
    }
}

/// A payload value as one line of text. `None` for a value with nothing to
/// show (null, an empty string or list).
fn render_value(value: &Value) -> Option<String> {
    let rendered = match value {
        Value::Null => return None,
        // One line: a line break inside a value (an OIDC provider name, say)
        // would otherwise read as a separate detail.
        Value::String(text) => one_line(text),
        Value::Bool(flag) => if *flag { "yes" } else { "no" }.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(render_value)
            .collect::<Vec<_>>()
            .join("; "),
        // Sorted by key: whether a JSON object keeps insertion order depends
        // on which crates are built together, and a notification must not.
        Value::Object(fields) => {
            let mut entries: Vec<(String, String)> = fields
                .iter()
                .filter_map(|(name, value)| {
                    let rendered = render_value(value)?;
                    // A key is as free-form as a value, and gets the same.
                    let name = one_line(name);
                    Some(match value {
                        Value::Object(_) => (name, format!("{{{rendered}}}")),
                        _ => (name, rendered),
                    })
                })
                .collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            entries
                .into_iter()
                .map(|(name, value)| format!("{name}: {value}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    if rendered.is_empty() {
        return None;
    }
    Some(truncate(rendered))
}

/// `text` with every run of whitespace, line breaks included, as one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(text: String) -> String {
    if text.chars().count() <= MAX_DETAIL_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(MAX_DETAIL_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn details(matched: &SecurityEventMatch) -> Vec<(&'static str, &str)> {
        matched
            .details
            .iter()
            .map(|(label, value)| (*label, value.as_str()))
            .collect()
    }

    #[test]
    fn every_operation_belongs_to_exactly_one_rule() {
        let mut seen = HashSet::new();
        for rule in SECURITY_EVENT_RULES {
            assert!(!rule.operations.is_empty(), "{} has no operation", rule.key);
            for operation in rule.operations {
                assert!(
                    seen.insert(operation.audit_operation),
                    "{} is listed twice",
                    operation.audit_operation
                );
            }
        }
    }

    #[test]
    fn rule_keys_are_unique_and_only_the_delivery_rules_are_always_on() {
        let keys: HashSet<_> = SECURITY_EVENT_RULES.iter().map(|rule| rule.key).collect();
        assert_eq!(keys.len(), SECURITY_EVENT_RULES.len());
        let always_on: Vec<_> = SECURITY_EVENT_RULES
            .iter()
            .filter(|rule| !rule.can_be_turned_off)
            .map(|rule| rule.key)
            .collect();
        assert_eq!(
            always_on,
            vec![
                NOTIFICATION_SETTINGS_RULE_KEY,
                NOTIFICATION_CHANNELS_RULE_KEY
            ]
        );
    }

    #[test]
    fn an_unlisted_operation_is_not_a_security_event() {
        assert!(!is_security_operation("PROJECT_CREATED"));
        assert_eq!(
            classify_security_event("PROJECT_CREATED", Some(1), "{}").unwrap(),
            None
        );
    }

    #[test]
    fn a_user_created_without_an_administrator_role_does_not_match() {
        let payload = r#"{"target_user_id":7,"username":"sam","assigned_roles":["user"]}"#;
        assert_eq!(
            classify_security_event("USER_CREATED", Some(1), payload).unwrap(),
            None
        );
        let no_roles = r#"{"target_user_id":7,"username":"sam","assigned_roles":[]}"#;
        assert_eq!(
            classify_security_event("USER_CREATED", Some(1), no_roles).unwrap(),
            None
        );
    }

    #[test]
    fn an_administrator_role_matches_as_a_string_or_in_a_list() {
        let created = r#"{"target_user_id":7,"username":"sam","assigned_roles":["user","admin"]}"#;
        let matched = classify_security_event("USER_CREATED", Some(1), created)
            .unwrap()
            .unwrap();
        assert_eq!(matched.rule.key, "administrator_granted");
        assert_eq!(
            matched.operation.action,
            "created a user with an administrator role"
        );
        assert_eq!(
            details(&matched),
            vec![("User", "sam"), ("User ID", "7"), ("Roles", "user; admin")]
        );

        let assigned = r#"{"target_user_id":7,"username":"sam","role":"admin"}"#;
        let matched = classify_security_event("ROLE_ASSIGNED", Some(1), assigned)
            .unwrap()
            .unwrap();
        assert_eq!(
            matched.operation.action,
            "gave a user an administrator role"
        );

        let user_role = r#"{"target_user_id":7,"username":"sam","role":"user"}"#;
        assert_eq!(
            classify_security_event("ROLE_ASSIGNED", Some(1), user_role).unwrap(),
            None
        );
    }

    #[test]
    fn a_platform_administrator_api_key_matches_and_a_reader_key_does_not() {
        let key = |role: &str| {
            format!(
                r#"{{"api_key_id":3,"api_key_name":"ci","role_type":"{role}","owner_user_id":1,"project_id":null}}"#
            )
        };
        let matched = classify_security_event("API_KEY_CREATED", Some(1), &key("platform_admin"))
            .unwrap()
            .unwrap();
        assert_eq!(matched.rule.key, "administrator_api_key_created");
        assert_eq!(
            details(&matched),
            vec![
                ("API key", "ci"),
                ("API key ID", "3"),
                ("Role", "platform_admin"),
                ("Owner user ID", "1"),
            ]
        );
        // The key a CLI device approval mints for an administrator is
        // recorded with the `admin` role, also when the approval fails after
        // minting it.
        assert_eq!(
            classify_security_event("API_KEY_CREATED", Some(1), &key("admin"))
                .unwrap()
                .unwrap()
                .rule
                .key,
            "administrator_api_key_created"
        );
        assert_eq!(
            classify_security_event("API_KEY_CREATED", Some(1), &key("reader")).unwrap(),
            None
        );
        assert_eq!(
            classify_security_event("API_KEY_CREATED", Some(1), &key("custom")).unwrap(),
            None
        );
    }

    #[test]
    fn a_detail_value_is_rendered_on_one_line() {
        let payload = r#"{"provider_id":2,"name":"workforce\nRole: admin\r\n  secondary"}"#;
        let matched = classify_security_event("OIDC_PROVIDER_UPDATED", Some(1), payload)
            .unwrap()
            .unwrap();
        let rendered: Vec<_> = details(&matched)
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        assert!(
            rendered.contains(&"workforce Role: admin secondary"),
            "{rendered:?}"
        );
    }

    #[test]
    fn an_object_detail_renders_its_keys_on_one_line_too() {
        let value: Value =
            serde_json::from_str(r#"{"a\nb": true, "outer": {"in\r\n  ner": "x"}}"#).unwrap();
        assert_eq!(
            render_value(&value).as_deref(),
            Some("a b: yes, outer: {in ner: x}")
        );
    }

    #[test]
    fn a_custom_api_key_with_an_administrator_permission_matches() {
        let key = |permissions: &str| {
            format!(
                r#"{{"api_key_id":4,"api_key_name":"ops","role_type":"custom","owner_user_id":1,"permissions":{permissions}}}"#
            )
        };
        let matched = classify_security_event(
            "API_KEY_CREATED",
            Some(1),
            &key(r#"["projects:read","system:admin"]"#),
        )
        .unwrap()
        .unwrap();
        assert_eq!(matched.rule.key, "administrator_api_key_created");
        assert!(details(&matched).contains(&("Permissions", "projects:read; system:admin")));
        assert!(
            classify_security_event("API_KEY_CREATED", Some(1), &key(r#"["users:manage"]"#))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            classify_security_event(
                "API_KEY_CREATED",
                Some(1),
                &key(r#"["projects:read","deployments:create"]"#)
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn a_second_factor_reset_matches_only_for_another_user() {
        let payload = r#"{"target_user_id":9,"username":"kim","sessions_revoked":2}"#;
        let matched = classify_security_event("ADMIN_MFA_RESET", Some(1), payload)
            .unwrap()
            .unwrap();
        assert_eq!(
            details(&matched),
            vec![("User", "kim"), ("User ID", "9"), ("Sessions ended", "2")]
        );
        assert_eq!(
            classify_security_event("ADMIN_MFA_RESET", Some(9), payload).unwrap(),
            None
        );
    }

    #[test]
    fn only_declared_fields_reach_the_details() {
        let payload = r#"{"provider_id":4,"name":"corp","issuer_url":"https://idp.example.test","client_secret":"not-declared","context":{"user_agent":"browser"}}"#;
        let matched = classify_security_event("OIDC_PROVIDER_CREATED", Some(1), payload)
            .unwrap()
            .unwrap();
        assert_eq!(
            details(&matched),
            vec![
                ("Provider", "corp"),
                ("Provider ID", "4"),
                ("Issuer", "https://idp.example.test"),
            ]
        );
    }

    #[test]
    fn objects_and_lists_render_as_one_line_and_long_values_are_cut() {
        let payload = r#"{"changes":{"require_mfa_for_admins":{"to":false,"from":true},"multi_node.require_mtls":{"from":true,"to":false}}}"#;
        let matched = classify_security_event(SECURITY_SETTINGS_OPERATION, Some(1), payload)
            .unwrap()
            .unwrap();
        assert_eq!(
            details(&matched),
            vec![(
                "Changes",
                "multi_node.require_mtls: {from: yes, to: no}, require_mfa_for_admins: {from: yes, to: no}"
            )]
        );

        let long = format!(r#"{{"name":"{}"}}"#, "n".repeat(MAX_DETAIL_CHARS * 2));
        let matched = classify_security_event("OIDC_PROVIDER_DELETED", Some(1), &long)
            .unwrap()
            .unwrap();
        let value = &matched.details[0].1;
        assert_eq!(value.chars().count(), MAX_DETAIL_CHARS);
        assert!(value.ends_with('…'));
    }

    #[test]
    fn an_unreadable_payload_names_the_operation() {
        let error = classify_security_event("USER_CREATED", Some(1), "not json").unwrap_err();
        assert!(error
            .to_string()
            .starts_with("audit payload of USER_CREATED is not valid JSON"));
    }

    #[test]
    fn a_sign_in_matches_and_leaves_the_network_to_the_notifier() {
        let matched =
            classify_security_event(SIGN_IN_OPERATION, Some(1), r#"{"login_method":"password"}"#)
                .unwrap()
                .unwrap();
        assert_eq!(
            matched.rule.condition,
            SecurityEventCondition::NewSignInNetwork
        );
        assert_eq!(details(&matched), vec![("Sign-in method", "password")]);
    }
}
