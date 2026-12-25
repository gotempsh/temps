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
/// administer the instance, let it give anyone an administrator role, or
/// (`settings:write`) decide how administrators and nodes must authenticate
/// and who is told of security events. A key
/// given one through a custom permission list is reported like a key given
/// the role. Other permissions only administrators hold are not listed: they
/// widen what a key reaches without making it an administrator. `temps-authz`
/// checks that only [`ADMINISTRATOR_ROLES`] hold these.
pub const ADMINISTRATOR_PERMISSIONS: &[&str] = &["system:admin", "users:manage", "settings:write"];

/// Longest rendered value of one detail, in characters. A longer value is cut
/// and ends with an ellipsis.
pub const MAX_DETAIL_CHARS: usize = 240;

/// Notification severity a rule is sent at: shown with the notification, and
/// what a receiving system can filter on. It does not select destinations;
/// security notifications go to the ones an administrator approved.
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
    /// Rows about an administrator's account: `role_field`, when present,
    /// names a role in [`ADMINISTRATOR_ROLES`]; otherwise `field` is not
    /// `false`. A row that could not say whether the account is an
    /// administrator's is reported.
    AdministratorAccount {
        field: &'static str,
        role_field: &'static str,
    },
    /// Rows where the user in `target_field` is not the actor.
    AnotherUser { target_field: &'static str },
    /// Rows where `field` is `true`: the audited change affects a destination
    /// approved to receive security notifications.
    SecurityDestination { field: &'static str },
    /// Completed sign-ins by an administrator from a network not remembered
    /// for that account. A row that names a [`SIGN_IN_PENDING_FIELD`],
    /// records a [`DEVICE_APPROVAL_METHOD`], or says the account was not an
    /// administrator ([`SIGN_IN_ADMINISTRATOR_FIELD`]), does not count;
    /// whether the network is new is not in the payload, so the notifier
    /// decides that.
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

/// Key of the rule that reports a destination of security notifications being
/// changed or removed: the other way to stop them from reaching someone, so
/// it cannot be turned off either.
pub const NOTIFICATION_CHANNELS_RULE_KEY: &str = "notification_channels_changed";

/// Audit operation recorded when the security notification settings change.
pub const NOTIFICATION_SETTINGS_OPERATION: &str = "SECURITY_NOTIFICATION_SETTINGS_UPDATED";

/// Audit operation recorded when a security-relevant instance setting
/// changes value.
pub const SECURITY_SETTINGS_OPERATION: &str = "SECURITY_SETTINGS_UPDATED";

/// Audit operation recorded when a worker node registers with the control
/// plane.
pub const NODE_REGISTERED_OPERATION: &str = "NODE_REGISTERED";

/// Audit operation of a sign-in that needed no second factor, or that reached
/// a step still to be completed, which it then names in
/// [`SIGN_IN_PENDING_FIELD`].
pub const SIGN_IN_OPERATION: &str = "LOGIN_SUCCESS";

/// Payload field of a sign-in row: the step still to be completed before the
/// account is signed in (a second factor, a required password change).
/// Absent once it is.
pub const SIGN_IN_PENDING_FIELD: &str = "pending_step";

/// Payload field of a sign-in row: how the account signed in.
pub const SIGN_IN_METHOD_FIELD: &str = "login_method";

/// [`SIGN_IN_METHOD_FIELD`] of the row recorded when a signed-in user lets a
/// command line tool in. Nobody signs in from the network it names: the
/// session was there already, and the key it mints is recorded on its own.
pub const DEVICE_APPROVAL_METHOD: &str = "cli_device";

/// Payload field of a sign-in row: whether the account held a role in
/// [`ADMINISTRATOR_ROLES`] when it signed in. Absent when that could not be
/// read.
pub const SIGN_IN_ADMINISTRATOR_FIELD: &str = "administrator";

/// Payload field of a change to an account: whether it affects how an
/// administrator reaches the instance. For an update of the account, its
/// email address changed as well. Absent when the account's roles could not
/// be read.
pub const AFFECTS_ADMINISTRATOR_FIELD: &str = "affects_administrator";

/// Audit operation recorded when Temps Cloud features are switched on or off.
pub const CLOUD_FEATURES_OPERATION: &str = "CLOUD_FEATURES_UPDATED";

/// Audit operation recorded when the instance is linked to a Temps Cloud
/// account, which may be another one than before.
pub const CLOUD_CONNECTED_OPERATION: &str = "CLOUD_LINK_CONNECTED";

/// Audit operation recorded when the Temps Cloud link is removed.
pub const CLOUD_DISCONNECTED_OPERATION: &str = "CLOUD_LINK_DISCONNECTED";

/// Audit operation recorded when the OIDC provider Temps Cloud manages for
/// console access was deleted: console access switched off, the instance
/// disconnected, or Temps Cloud asked for it over the link. Recorded only
/// when a provider really was deleted, so it is one notification for each
/// deletion and none when there was nothing to remove.
pub const CLOUD_CONSOLE_OIDC_REVOKED_OPERATION: &str = "cloud.console_oidc_provider.revoked";

/// Payload field of a change to a notification provider or to the Temps Cloud
/// link: whether it affects a destination approved to receive security
/// notifications.
pub const SECURITY_DESTINATION_FIELD: &str = "receives_security_events";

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
            op(
                "SSO_ROLE_ELEVATION_CONFIRMED",
                "confirmed the administrator role a user's sign-in asked for",
            ),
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
        key: "administrator_account_changed",
        label: "Administrator account changed or removed",
        description: "An administrator loses a role, is deleted or restored, has their password reset by someone else, or gets a new email address.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op("USER_UPDATED", "changed the email address of an administrator"),
            op("ROLE_REMOVED", "took an administrator role away from a user"),
            op("USER_DELETED", "deleted an administrator"),
            op("USER_RESTORED", "restored a deleted administrator"),
            op("ADMIN_PASSWORD_RESET", "reset the password of an administrator"),
        ],
        condition: SecurityEventCondition::AdministratorAccount {
            field: AFFECTS_ADMINISTRATOR_FIELD,
            role_field: "role",
        },
        details: &[
            detail("User", "username"),
            detail("User ID", "target_user_id"),
            detail("Role", "role"),
            detail("Previous email address", "previous_email"),
            detail("New email address", "new_values.email"),
            detail("Changed through", "source"),
            detail("Sign-in provider", "provider_name"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "administrator_api_key_created",
        label: "Administrator API key created or rotated",
        description: "An API key with an administrator role, or with the \
                      system:admin, users:manage or settings:write permission, \
                      is created or gets a new secret through the console, the \
                      API or a CLI sign-in. Not covered, and not in the audit \
                      log: a key created with a command on the server itself, \
                      such as temps api-key.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op(
                "API_KEY_CREATED",
                "created an API key with administrator access",
            ),
            op(
                "API_KEY_ROTATED",
                "rotated an API key with administrator access",
            ),
        ],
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
        description: "An OIDC provider or one of its role mappings is created, \
                      changed or deleted. That includes the provider Temps Cloud \
                      manages, deleted when its console access is switched off \
                      or the instance is disconnected.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op("OIDC_PROVIDER_CREATED", "created an OIDC provider"),
            op("OIDC_PROVIDER_UPDATED", "changed an OIDC provider"),
            op("OIDC_PROVIDER_DELETED", "deleted an OIDC provider"),
            op("OIDC_ROLE_MAPPING_CREATED", "created an OIDC role mapping"),
            op("OIDC_ROLE_MAPPING_DELETED", "deleted an OIDC role mapping"),
            op(
                CLOUD_CONSOLE_OIDC_REVOKED_OPERATION,
                "deleted the OIDC provider that Temps Cloud manages for console access, \
                 and ended its sessions",
            ),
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
            detail("Requested by", "context.requested_by"),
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
        description: "Who needs a second factor to sign in or before sensitive actions, mutual TLS for worker nodes or the legacy shared node token is changed.",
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
        key: "console_access_changed",
        label: "Console access or trusted proxies changed",
        description: "The addresses and hosts allowed to reach the console change, or whose forwarded client address Temps believes.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op(
                "ADMIN_GATE_UPDATED",
                "changed who may reach the console",
            ),
            op(
                "FORWARDED_IP_TRUST_UPDATED",
                "changed which proxies may set the client address",
            ),
        ],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Previously allowed addresses", "old_allowed_ips"),
            detail("Allowed addresses", "new_allowed_ips"),
            detail("Previously allowed hosts", "old_allowed_hosts"),
            detail("Allowed hosts", "new_allowed_hosts"),
            detail("Trusted forwarded addresses before", "old_trust_forwarded_for"),
            detail("Trusts forwarded addresses", "new_trust_forwarded_for"),
            detail("Trusted a local proxy before", "previous_enabled"),
            detail("Trusts a local proxy", "new_enabled"),
            detail("Previously trusted proxies", "previous_cidrs"),
            detail("Trusted proxies", "new_cidrs"),
        ],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "plugin_grants_changed",
        label: "Plugin permissions changed",
        description: "What an external plugin may read or do on this instance is changed.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op(
            "EXTERNAL_PLUGIN_GRANTS_CHANGED",
            "changed what an external plugin may do",
        )],
        condition: SecurityEventCondition::Always,
        details: &[detail("Plugin", "plugin_name")],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: "administrator_new_network_sign_in",
        label: "Administrator sign-in from a new network",
        description: "An administrator signs in from a network not seen for that account before. Another connection of the same internet provider in the same country counts as the same network.",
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
        details: &[detail("Sign-in method", SIGN_IN_METHOD_FIELD)],
        can_be_turned_off: true,
    },
    SecurityEventRule {
        key: NOTIFICATION_SETTINGS_RULE_KEY,
        label: "Security notifications changed",
        description: "A security notification is turned on or off, or a destination is approved or removed. Always sent.",
        severity: SecurityEventSeverity::Critical,
        operations: &[op(
            NOTIFICATION_SETTINGS_OPERATION,
            "changed which security notifications are sent, or to whom",
        )],
        condition: SecurityEventCondition::Always,
        details: &[
            detail("Turned off", "turned_off"),
            detail("Turned on", "turned_on"),
            detail("Destinations approved", "destinations_approved"),
            detail("Destinations removed", "destinations_removed"),
        ],
        can_be_turned_off: false,
    },
    SecurityEventRule {
        key: NOTIFICATION_CHANNELS_RULE_KEY,
        label: "Security notification destination changed or removed",
        description: "A notification provider approved to receive security notifications is changed or deleted, or Temps Cloud is while it receives them. Always sent.",
        severity: SecurityEventSeverity::Critical,
        operations: &[
            op(
                "NOTIFICATION_PROVIDER_UPDATED",
                "changed a notification provider that receives security notifications",
            ),
            op(
                "NOTIFICATION_PROVIDER_DELETED",
                "deleted a notification provider that received security notifications",
            ),
            op(
                CLOUD_FEATURES_OPERATION,
                "switched Temps Cloud notifications, which carry security notifications, on or off",
            ),
            op(
                CLOUD_CONNECTED_OPERATION,
                "linked this instance to a Temps Cloud account that now receives security notifications",
            ),
            op(
                CLOUD_DISCONNECTED_OPERATION,
                "disconnected Temps Cloud, which received security notifications",
            ),
        ],
        condition: SecurityEventCondition::SecurityDestination {
            field: SECURITY_DESTINATION_FIELD,
        },
        details: &[
            detail("Provider ID", "provider_id"),
            detail("Provider type", "provider_type"),
            detail(
                "Temps Cloud notifications before",
                "previous_features.notifications_enabled",
            ),
            detail(
                "Temps Cloud notifications",
                "new_features.notifications_enabled",
            ),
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
    /// For a sign-in, whether the account was an administrator when it signed
    /// in; `None` when the row does not say.
    pub signed_in_as_administrator: Option<bool>,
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
/// [`SecurityEventCondition::NewSignInNetwork`] match still has to be judged:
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
        SecurityEventCondition::Always => true,
        SecurityEventCondition::NewSignInNetwork => {
            lookup(&payload, SIGN_IN_PENDING_FIELD).is_none_or(Value::is_null)
                && lookup(&payload, SIGN_IN_METHOD_FIELD).and_then(Value::as_str)
                    != Some(DEVICE_APPROVAL_METHOD)
                && signed_in_as_administrator(&payload) != Some(false)
        }
        SecurityEventCondition::SecurityDestination { field } => {
            lookup(&payload, field).and_then(Value::as_bool) == Some(true)
        }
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
        SecurityEventCondition::AdministratorAccount { field, role_field } => {
            match lookup(&payload, role_field).filter(|role| !role.is_null()) {
                Some(role) => names_administrator_role(role),
                None => lookup(&payload, field).and_then(Value::as_bool) != Some(false),
            }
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
                .and_then(|value| match value {
                    // Known to be one URL, so all of it is read as one.
                    Value::String(url) if detail.field.ends_with("_url") => {
                        render_value(&Value::String(url_without_credentials(url)))
                    }
                    value => render_value(value),
                })
                .map(|value| (detail.label, value))
        })
        .collect();
    Ok(Some(SecurityEventMatch {
        rule,
        operation,
        details,
        signed_in_as_administrator: signed_in_as_administrator(&payload),
    }))
}

fn signed_in_as_administrator(payload: &Value) -> Option<bool> {
    lookup(payload, SIGN_IN_ADMINISTRATOR_FIELD).and_then(Value::as_bool)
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
        Value::String(text) => without_url_credentials(&one_line(text)),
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

/// `url` without the user name and password it carries
/// (`https://user:password@host`), a password with spaces in it included.
/// For a value that is one URL; [`without_url_credentials`] is for text.
pub fn url_without_credentials(url: &str) -> String {
    let Some(scheme_end) = url.find("://").map(|start| start + 3) else {
        return url.to_string();
    };
    let (scheme, tail) = url.split_at(scheme_end);
    let authority_end = tail.find(['/', '?', '#', '\\']).unwrap_or(tail.len());
    match tail[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}{}", &tail[at + 1..]),
        None => url.to_string(),
    }
}

/// `text` without the user names and passwords the URLs in it carry. A URL
/// in text ends at the first space.
fn without_url_credentials(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_end) = rest.find("://").map(|start| start + 3) {
        let (scheme, tail) = rest.split_at(scheme_end);
        shown.push_str(scheme);
        let authority_end = tail
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '/' | '?' | '#' | '\\')
            })
            .unwrap_or(tail.len());
        rest = match tail[..authority_end].rfind('@') {
            Some(at) => &tail[at + 1..],
            None => tail,
        };
    }
    shown.push_str(rest);
    shown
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

/// How a notification names an account: `Ada <ada@example.test>`, with what
/// is known of it.
pub fn describe_account(user_id: i32, name: &str, email: &str) -> String {
    match (name.trim(), email.trim()) {
        ("", "") => format!("User #{user_id}"),
        (name, "") => name.to_string(),
        ("", email) => email.to_string(),
        (name, email) if name == email => name.to_string(),
        (name, email) => format!("{name} <{email}>"),
    }
}

/// The Temps Cloud destination of security notifications, for the code that
/// links the instance to Temps Cloud and switches its features. Turning
/// Cloud notifications off, or linking another account, decides who receives
/// security notifications just as editing a provider does.
#[async_trait::async_trait]
pub trait CloudSecurityDestination: Send + Sync {
    /// Whether Temps Cloud is approved to receive security notifications.
    /// `true` when that cannot be read, so the change is reported.
    async fn is_approved(&self) -> bool;

    /// Tell Temps Cloud, through the link as it is now, that `actor` (see
    /// [`describe_account`]) is about to do `operation`, which takes security
    /// notifications away from it. Called before the
    /// change: afterwards nothing can be sent there. Does nothing when it
    /// does not receive them, and gives up after a short time. When its
    /// approval is being removed at that moment, waits until the notice
    /// about that was attempted.
    async fn tell_before_leaving(
        &self,
        operation: &'static str,
        actor: &str,
        ip_address: Option<&str>,
    );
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

    /// `temps api-key` writes the key from a process of its own on the server
    /// host, which the running server's notifier does not see and which
    /// records no audit entry. The description shown in settings, the console
    /// and the CLI says so, and promises no other record of it.
    #[test]
    fn the_api_key_rule_says_that_keys_created_on_the_server_are_not_covered() {
        let description = security_event_rule("administrator_api_key_created")
            .expect("the rule exists")
            .description;
        assert!(
            description.contains(
                "Not covered, and not in the audit log: a key created with a command on \
                 the server itself, such as temps api-key."
            ),
            "{description}"
        );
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

    /// A sign-in stopped at a second factor or a required password change is
    /// not one: judged as completed, it would have its network remembered and
    /// hide the real sign-in that follows.
    #[test]
    fn a_sign_in_with_a_step_still_to_complete_does_not_match() {
        for pending in ["second_factor", "password_change"] {
            let payload = format!(r#"{{"login_method":"oidc","pending_step":"{pending}"}}"#);
            assert_eq!(
                classify_security_event(SIGN_IN_OPERATION, Some(1), &payload).unwrap(),
                None,
                "{pending}"
            );
        }
        assert!(classify_security_event(
            SIGN_IN_OPERATION,
            Some(1),
            r#"{"login_method":"oidc","pending_step":null}"#
        )
        .unwrap()
        .is_some());
    }

    /// Whoever approves a device login is signed in already. Taken for a
    /// sign-in, the approval would report one that never happened and have
    /// its network remembered, hiding a real sign-in from there.
    #[test]
    fn approving_a_device_login_is_not_a_sign_in() {
        let classify = |method: &str| {
            let payload = format!(r#"{{"login_method":"{method}","administrator":true}}"#);
            classify_security_event(SIGN_IN_OPERATION, Some(1), &payload).unwrap()
        };
        assert_eq!(classify(DEVICE_APPROVAL_METHOD), None);
        assert!(classify("password").is_some());
    }

    #[test]
    fn a_sign_in_is_judged_by_the_administrator_status_it_recorded() {
        let classify = |operation: &str, payload: &str| {
            classify_security_event(operation, Some(1), payload)
                .unwrap()
                .map(|matched| matched.signed_in_as_administrator)
        };
        for operation in [SIGN_IN_OPERATION, SECOND_FACTOR_SIGN_IN_OPERATION] {
            assert_eq!(
                classify(operation, r#"{"administrator":true}"#),
                Some(Some(true))
            );
            assert_eq!(classify(operation, r#"{"administrator":false}"#), None);
            // Not recorded: the notifier looks it up.
            assert_eq!(classify(operation, r#"{}"#), Some(None));
        }
    }

    #[test]
    fn a_provider_change_matches_only_for_an_approved_destination() {
        for operation in [
            "NOTIFICATION_PROVIDER_UPDATED",
            "NOTIFICATION_PROVIDER_DELETED",
        ] {
            let approved = r#"{"provider_id":2,"receives_security_events":true}"#;
            assert_eq!(
                classify_security_event(operation, Some(1), approved)
                    .unwrap()
                    .unwrap()
                    .rule
                    .key,
                NOTIFICATION_CHANNELS_RULE_KEY
            );
            for ordinary in [
                r#"{"provider_id":2,"receives_security_events":false}"#,
                r#"{"provider_id":2}"#,
            ] {
                assert_eq!(
                    classify_security_event(operation, Some(1), ordinary).unwrap(),
                    None
                );
            }
        }
        // Routes do not decide who receives security notifications.
        assert!(!is_security_operation("NOTIFICATION_ROUTE_DELETED"));
    }

    /// Every way to cut an administrator off or take over their account is
    /// reported, and the same change to an ordinary account is not.
    #[test]
    fn a_change_to_an_administrators_account_is_reported() {
        for operation in [
            "USER_UPDATED",
            "USER_DELETED",
            "USER_RESTORED",
            "ADMIN_PASSWORD_RESET",
        ] {
            let classify = |affects: Value| {
                let payload = serde_json::json!({
                    "username": "sam", "target_user_id": 7, "affects_administrator": affects,
                    "previous_email": "old@example.test",
                    "new_values": {"email": "new@example.test", "name": null},
                });
                classify_security_event(operation, Some(1), &payload.to_string()).unwrap()
            };
            let matched = classify(Value::Bool(true)).expect(operation);
            assert_eq!(matched.rule.key, "administrator_account_changed");
            assert_eq!(
                details(&matched),
                vec![
                    ("User", "sam"),
                    ("User ID", "7"),
                    ("Previous email address", "old@example.test"),
                    ("New email address", "new@example.test"),
                ]
            );
            assert!(classify(Value::Bool(false)).is_none(), "{operation}");
            // Roles that could not be read must not hide the change.
            assert!(classify(Value::Null).is_some(), "{operation}");
        }
        let removed = |role: &str| {
            let payload = serde_json::json!({"username": "sam", "target_user_id": 7, "role": role});
            classify_security_event("ROLE_REMOVED", Some(1), &payload.to_string()).unwrap()
        };
        assert!(removed("admin").is_some());
        assert!(removed("platform_admin").is_some());
        assert!(removed("user").is_none());
    }

    #[test]
    fn a_key_with_administrator_access_is_reported_when_created_or_rotated() {
        for operation in ["API_KEY_CREATED", "API_KEY_ROTATED"] {
            let classify = |payload: Value| {
                classify_security_event(operation, Some(1), &payload.to_string()).unwrap()
            };
            assert!(classify(serde_json::json!({"role_type": "admin"})).is_some());
            assert!(classify(
                serde_json::json!({"role_type": "custom", "permissions": ["settings:write"]})
            )
            .is_some());
            assert!(classify(
                serde_json::json!({"role_type": "custom", "permissions": ["settings:read"]})
            )
            .is_none());
        }
    }

    #[test]
    fn console_access_proxy_trust_and_plugin_grants_are_reported() {
        for (operation, payload, key, expected) in [
            (
                "ADMIN_GATE_UPDATED",
                serde_json::json!({"old_allowed_ips": ["203.0.113.0/24"], "new_allowed_ips": []}),
                "console_access_changed",
                vec![("Previously allowed addresses", "203.0.113.0/24")],
            ),
            (
                "FORWARDED_IP_TRUST_UPDATED",
                serde_json::json!({"previous_enabled": false, "new_enabled": true, "new_cidrs": ["10.0.0.0/8"]}),
                "console_access_changed",
                vec![
                    ("Trusted a local proxy before", "no"),
                    ("Trusts a local proxy", "yes"),
                    ("Trusted proxies", "10.0.0.0/8"),
                ],
            ),
            (
                "EXTERNAL_PLUGIN_GRANTS_CHANGED",
                serde_json::json!({"plugin_name": "reports", "sha256": null}),
                "plugin_grants_changed",
                vec![("Plugin", "reports")],
            ),
        ] {
            let matched = classify_security_event(operation, Some(1), &payload.to_string())
                .unwrap()
                .expect(operation);
            assert_eq!(matched.rule.key, key);
            assert_eq!(details(&matched), expected);
        }
    }

    /// Temps Cloud is a destination like a provider: a change to it is
    /// reported while it is approved, and not otherwise.
    #[test]
    fn a_change_to_temps_cloud_is_a_channel_change_while_it_receives_them() {
        for operation in [
            CLOUD_FEATURES_OPERATION,
            CLOUD_CONNECTED_OPERATION,
            CLOUD_DISCONNECTED_OPERATION,
        ] {
            let classify =
                |payload: &str| classify_security_event(operation, Some(1), payload).unwrap();
            let matched = classify(r#"{"receives_security_events": true}"#).expect(operation);
            assert_eq!(matched.rule.key, NOTIFICATION_CHANNELS_RULE_KEY);
            assert!(classify(r#"{"receives_security_events": false}"#).is_none());
            assert!(classify("{}").is_none());
        }
    }

    /// The provider Temps Cloud manages is single sign-on like any other: its
    /// deletion is reported under that rule. The switch that led to it is
    /// not, so a switch that deleted nothing reports nothing.
    #[test]
    fn deleting_the_provider_temps_cloud_manages_is_a_single_sign_on_change() {
        let matched = classify_security_event(
            CLOUD_CONSOLE_OIDC_REVOKED_OPERATION,
            Some(1),
            r#"{"action": "cloud.console_oidc_provider.revoked"}"#,
        )
        .unwrap()
        .expect("the deletion is a security event");
        assert_eq!(matched.rule.key, "single_sign_on_changed");
        assert!(matched
            .operation
            .action
            .starts_with("deleted the OIDC provider that Temps Cloud manages"));

        let switched_off = r#"{"new_features": {"console_access_enabled": false}}"#;
        assert!(
            classify_security_event(CLOUD_FEATURES_OPERATION, Some(1), switched_off)
                .unwrap()
                .is_none()
        );
    }

    /// Creating a provider or a route sends nobody security notifications:
    /// only an approval does, and that is reported on its own.
    #[test]
    fn creating_a_provider_or_a_route_is_not_a_security_event() {
        assert!(!is_security_operation("NOTIFICATION_PROVIDER_CREATED"));
        assert!(!is_security_operation("NOTIFICATION_ROUTE_CREATED"));
    }

    /// Free text that mentions a URL keeps what follows it.
    #[test]
    fn text_after_a_url_is_kept() {
        assert_eq!(
            without_url_credentials(
                "https://idp.example.test and https://me:secret@b.example.test, ask ops@example.test"
            ),
            "https://idp.example.test and https://b.example.test, ask ops@example.test"
        );
    }

    #[test]
    fn credentials_in_an_issuer_url_are_not_shown() {
        for (issuer, shown) in [
            (
                "https://client:s3cret@idp.example.test/realm",
                "https://idp.example.test/realm",
            ),
            (
                "https://client:p@ss@idp.example.test",
                "https://idp.example.test",
            ),
            (
                "https://client:two words@idp.example.test/realm",
                "https://idp.example.test/realm",
            ),
            (
                "https://client:tab\there and@there@idp.example.test/realm",
                "https://idp.example.test/realm",
            ),
            (
                "https://idp.example.test/realm?contact=ops@example.test",
                "https://idp.example.test/realm?contact=ops@example.test",
            ),
            ("ops@example.test", "ops@example.test"),
        ] {
            let payload = serde_json::json!({"issuer_url": issuer, "provider_id": 3});
            let matched =
                classify_security_event("OIDC_PROVIDER_CREATED", Some(1), &payload.to_string())
                    .unwrap()
                    .unwrap();
            assert_eq!(
                details(&matched),
                vec![("Provider ID", "3"), ("Issuer", shown)]
            );
        }
    }
}
