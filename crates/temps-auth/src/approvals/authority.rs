// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whose rights a gated handler applies.
//!
//! An approved request runs with the approver's [`AuthContext`], and the
//! approver is an administrator. That is what lets the gated change through;
//! it is not a reason to let through anything else the request does. A
//! handler that decides on more than its guards (which databases may be
//! linked, whether a limit may be exceeded, whose Git account is used) asks
//! [`RequestAuthority`], which answers for the person who asked.

use temps_core::ApprovedChange;

use crate::context::AuthContext;
use crate::permissions::{Permission, Role};

/// The rights of whoever a change belongs to: the caller, or for an approved
/// change the person who asked for it, as they are when it runs.
#[derive(Clone, Copy)]
pub enum RequestAuthority<'a> {
    Caller(&'a AuthContext),
    Requester(&'a ApprovedChange),
}

impl<'a> RequestAuthority<'a> {
    /// `approved` is the handler's `Option<Extension<ApprovedChange>>`.
    pub fn of(auth: &'a AuthContext, approved: Option<&'a ApprovedChange>) -> Self {
        approved.map_or(Self::Caller(auth), Self::Requester)
    }

    /// The account the change belongs to; `None` when there is none.
    pub fn user_id(&self) -> Option<i32> {
        match self {
            Self::Caller(auth) => auth.user_id_opt(),
            Self::Requester(approved) => approved.requested_by(),
        }
    }

    pub fn has_permission(&self, permission: &Permission) -> bool {
        match self {
            Self::Caller(auth) => auth.has_permission(permission),
            Self::Requester(approved) => approved
                .requester_rights()
                .permissions
                .contains(&permission.to_string()),
        }
    }

    /// Whether they run the instance, so that membership of a project's team
    /// does not restrict them.
    pub fn administers(&self) -> bool {
        match self {
            Self::Caller(auth) => auth.is_admin() || auth.has_role(&Role::PlatformAdmin),
            Self::Requester(approved) => approved.requester_rights().administers,
        }
    }
}

impl<'a> From<&'a AuthContext> for RequestAuthority<'a> {
    fn from(auth: &'a AuthContext) -> Self {
        Self::Caller(auth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::test_support::session_of;
    use temps_core::RequesterRights;

    #[test]
    fn an_approved_change_has_the_rights_of_whoever_asked_not_of_the_approver() {
        let approver = session_of(9, Role::Admin);
        let approved = ApprovedChange::new(41, "create_project")
            .with_requested_by(Some(7))
            .with_requester_rights(RequesterRights {
                administers: false,
                permissions: vec![Permission::ProjectsCreate.to_string()],
            });

        let asked = RequestAuthority::of(&approver, Some(&approved));
        assert_eq!(asked.user_id(), Some(7));
        assert!(!asked.administers());
        assert!(asked.has_permission(&Permission::ProjectsCreate));
        assert!(!asked.has_permission(&Permission::SettingsWrite));

        let caller = RequestAuthority::of(&approver, None);
        assert_eq!(caller.user_id(), Some(9));
        assert!(caller.administers());
        assert!(caller.has_permission(&Permission::SettingsWrite));
    }

    #[test]
    fn an_approved_change_that_names_no_rights_has_none() {
        let approver = session_of(9, Role::Admin);
        let approved = ApprovedChange::new(41, "create_project");
        let asked = RequestAuthority::of(&approver, Some(&approved));
        assert_eq!(asked.user_id(), None);
        assert!(!asked.administers());
        assert!(!asked.has_permission(&Permission::ProjectsRead));
    }
}
