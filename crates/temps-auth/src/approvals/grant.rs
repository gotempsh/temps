// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What whoever asked for a change was allowed to do when they asked.
//!
//! A handler checks more than the one permission a request names: that the
//! caller administers the instance, or holds the permissions of everything a
//! large request touches. The approved request runs as the approver, who
//! passes all of those, so none of them would notice that the requester has
//! been demoted since. Keeping the whole grant and refusing the approval once
//! it has shrunk covers every such check, a future one included.

use temps_core::RequesterRights;
use temps_entities::api_keys;

use crate::context::AuthContext;
use crate::permissions::{Permission, Role};

/// A role, with the permissions it is narrowed to when they are not the
/// role's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RequesterGrant {
    role: Role,
    permissions: Option<Vec<Permission>>,
}

impl RequesterGrant {
    pub(super) fn of(auth: &AuthContext) -> Self {
        let plain = auth.custom_permissions.is_none()
            && !auth.is_plugin_delegated()
            && !auth.is_deployment_token();
        Self {
            role: auth.effective_role.clone(),
            permissions: (!plain).then(|| {
                // `Permission::all` is what an API key is offered, and leaves
                // out some of what one can hold: also ask about everything an
                // administrator has and whatever this caller names.
                let mut held: Vec<Permission> = Vec::new();
                for permission in Permission::all()
                    .iter()
                    .chain(Role::Admin.permissions())
                    .chain(auth.custom_permissions.iter().flatten())
                {
                    if auth.has_permission(permission) && !held.contains(permission) {
                        held.push(*permission);
                    }
                }
                held
            }),
        }
    }

    pub(super) fn of_role(role: Role) -> Self {
        Self {
            role,
            permissions: None,
        }
    }

    /// What authenticating with `key` allows while its owner has
    /// `owner_role`; `None` for a key whose role is unknown.
    pub(super) fn of_key(key: &api_keys::Model, owner_role: &Role) -> Option<Self> {
        let granted = key
            .permissions
            .as_deref()
            .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| Permission::from_str(name))
                    .collect()
            });
        let role = if key.role_type == "custom" {
            None
        } else {
            Some(Role::from_str(&key.role_type)?)
        };
        let (role, permissions) =
            crate::apikey_service::cap_api_key_grant(role, granted, owner_role);
        Some(match role {
            Some(role) => Self::of_role(role),
            None => Self {
                role: Role::Custom,
                permissions: Some(permissions.unwrap_or_default()),
            },
        })
    }

    pub(super) fn allows(&self, permission: &Permission) -> bool {
        match &self.permissions {
            Some(permissions) => permissions.contains(permission),
            None => self.role.has_permission(permission),
        }
    }

    /// What a handler of the approved change is told about the requester.
    pub(super) fn rights(&self) -> RequesterRights {
        RequesterRights {
            administers: matches!(self.role, Role::Admin | Role::PlatformAdmin),
            permissions: self
                .permissions
                .as_deref()
                .unwrap_or_else(|| self.role.permissions())
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }

    /// Whether this allows everything `asked` did: its permissions, and
    /// administering the instance, which handlers ask of the role itself.
    pub(super) fn covers(&self, asked: &Self) -> bool {
        let administers = match asked.role {
            Role::Admin => self.role == Role::Admin,
            Role::PlatformAdmin => matches!(self.role, Role::Admin | Role::PlatformAdmin),
            Role::User
            | Role::Reader
            | Role::ApiReader
            | Role::Custom
            | Role::MetricsIngest
            | Role::VaultLauncher => true,
        };
        let asked_permissions = match &asked.permissions {
            Some(permissions) => permissions.as_slice(),
            None => asked.role.permissions(),
        };
        administers
            && asked_permissions
                .iter()
                .all(|permission| self.allows(permission))
    }

    /// `role`, or `role:permission,permission` in a fixed order, so the same
    /// grant is always the same text.
    pub(super) fn to_stored(&self) -> String {
        match &self.permissions {
            None => self.role.to_string(),
            Some(permissions) => {
                let mut names: Vec<String> = permissions.iter().map(ToString::to_string).collect();
                names.sort_unstable();
                format!("{}:{}", self.role, names.join(","))
            }
        }
    }

    /// `None` when it names a role or a permission this version does not
    /// know: nothing can be said to cover it.
    pub(super) fn from_stored(stored: &str) -> Option<Self> {
        let Some((role, names)) = stored.split_once(':') else {
            return Role::from_str(stored).map(Self::of_role);
        };
        let permissions = names
            .split(',')
            .filter(|name| !name.is_empty())
            .map(Permission::from_str)
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            role: Role::from_str(role)?,
            permissions: Some(permissions),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::test_support::{session_of, user};

    fn custom(permissions: &[Permission]) -> RequesterGrant {
        RequesterGrant {
            role: Role::Custom,
            permissions: Some(permissions.to_vec()),
        }
    }

    #[test]
    fn a_smaller_grant_does_not_cover_a_larger_one() {
        let role = RequesterGrant::of_role;
        for (now, asked, covers) in [
            (role(Role::Admin), role(Role::Admin), true),
            (role(Role::User), role(Role::User), true),
            // Promoted since: they may do more, not less.
            (role(Role::Admin), role(Role::User), true),
            (role(Role::Admin), role(Role::PlatformAdmin), true),
            (role(Role::User), role(Role::Admin), false),
            (role(Role::PlatformAdmin), role(Role::Admin), false),
            (role(Role::User), role(Role::PlatformAdmin), false),
            (role(Role::Reader), role(Role::User), false),
            (
                custom(&[Permission::ProjectsWrite, Permission::ProjectsRead]),
                custom(&[Permission::ProjectsWrite]),
                true,
            ),
            (
                custom(&[Permission::ProjectsRead]),
                custom(&[Permission::ProjectsWrite, Permission::ProjectsRead]),
                false,
            ),
            // Every permission of an administrator is still not the role.
            (custom(&Permission::all()), role(Role::Admin), false),
        ] {
            assert_eq!(now.covers(&asked), covers, "{now:?} covers {asked:?}");
        }
    }

    #[test]
    fn a_grant_reads_back_as_it_was_stored() {
        for grant in [
            RequesterGrant::of_role(Role::Admin),
            RequesterGrant::of_role(Role::User),
            custom(&[]),
            custom(&[Permission::ProjectsRead, Permission::ProjectsWrite]),
        ] {
            let stored = grant.to_stored();
            assert_eq!(
                RequesterGrant::from_stored(&stored),
                Some(grant),
                "{stored}"
            );
        }
        assert_eq!(
            custom(&[Permission::ProjectsWrite, Permission::ProjectsRead]).to_stored(),
            "custom:projects:read,projects:write"
        );
        assert_eq!(RequesterGrant::from_stored("owner"), None);
        assert_eq!(RequesterGrant::from_stored("custom:projects:fly"), None);
    }

    #[test]
    fn a_grant_is_what_the_caller_may_do_not_what_the_account_may() {
        assert_eq!(
            RequesterGrant::of(&session_of(7, Role::Admin)).to_stored(),
            "admin"
        );
        let key = AuthContext::new_api_key(
            user(7, true),
            None,
            Some(vec![Permission::ProjectsWrite]),
            "automation".to_string(),
            5,
        );
        assert_eq!(
            RequesterGrant::of(&key).to_stored(),
            "custom:projects:write"
        );
    }

    /// A key may hold a permission the list keys are offered leaves out, such
    /// as `containers:exec`. Unrecorded, losing it would go unnoticed and the
    /// approver's own would let it through.
    #[test]
    fn a_key_records_every_permission_it_holds() {
        let through_key = |permission: &Permission| {
            AuthContext::new_api_key(
                user(7, true),
                None,
                Some(vec![Permission::EnvironmentsWrite, *permission]),
                "automation".to_string(),
                5,
            )
        };
        for permission in Role::all().iter().flat_map(|role| role.permissions()) {
            let asked = RequesterGrant::of(&through_key(permission));
            assert!(asked.allows(permission), "{permission} was not recorded");
            let read_back = RequesterGrant::from_stored(&asked.to_stored())
                .unwrap_or_else(|| panic!("{permission} does not read back"));
            assert!(
                read_back.covers(&asked) && asked.covers(&read_back),
                "{permission}"
            );
        }
        let asked = RequesterGrant::of(&through_key(&Permission::ContainersExec));
        assert_eq!(
            asked.to_stored(),
            "custom:containers:exec,environments:write"
        );
        assert!(!custom(&[Permission::EnvironmentsWrite]).covers(&asked));
    }
}
