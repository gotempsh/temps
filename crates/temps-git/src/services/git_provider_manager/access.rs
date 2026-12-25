// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may use a git connection: one rule, [`GitProviderManager::authorize`],
//! for every caller that acts through a connection's credential.
//!
//! A connection is used by a caller when:
//!
//! 1. the caller holds `git_repositories:read` for [`ConnectionAccess::Read`],
//!    or `git_repositories:write` for [`ConnectionAccess::Write`];
//! 2. the connection is active;
//! 3. the caller connected it, or its scope is
//!    [`GitConnectionScope::Team`].
//!
//! Managing a connection (reauthorizing, deleting it, changing its scope) is
//! not using it and keeps its own owner-or-admin rule.

use super::*;
use temps_auth::{AuthContext, Permission, RequestAuthority};
use temps_entities::git_provider_connections::GitConnectionScope;
use temps_entities::users;

/// What a caller wants to do through a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionAccess {
    /// Read a repository: copy it into a sandbox, deploy it, list its files.
    Read,
    /// Change a repository: create it, commit to it, open a pull request.
    Write,
}

impl ConnectionAccess {
    fn permission(self) -> Permission {
        match self {
            Self::Read => Permission::GitRepositoriesRead,
            Self::Write => Permission::GitRepositoriesWrite,
        }
    }
}

/// Who is asking to use a connection, and what their permissions allow.
///
/// Built from the request's [`AuthContext`], so an API key limited to fewer
/// permissions than its user's role is held to the key's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionCaller {
    user_id: i32,
    may_read: bool,
    may_write: bool,
}

impl ConnectionCaller {
    pub fn from_auth(auth: &AuthContext) -> Self {
        Self {
            user_id: auth.user_id(),
            may_read: auth.has_permission(&Permission::GitRepositoriesRead),
            may_write: auth.has_permission(&Permission::GitRepositoriesWrite),
        }
    }

    /// The caller, or for an approved change the person who asked for it
    /// (ADR-136): the approver, who runs it, lends neither their own
    /// connections nor their permissions. A request with no account behind it
    /// uses none.
    pub fn from_authority(authority: RequestAuthority<'_>) -> Self {
        match authority {
            RequestAuthority::Caller(auth) => Self::from_auth(auth),
            RequestAuthority::Requester(approved) => {
                let requester = approved.requested_by();
                let may = |permission| requester.is_some() && authority.has_permission(permission);
                Self {
                    user_id: requester.unwrap_or_default(),
                    may_read: may(&Permission::GitRepositoriesRead),
                    may_write: may(&Permission::GitRepositoriesWrite),
                }
            }
        }
    }

    /// A caller whose permission for `access` an HTTP handler has already
    /// required with `permission_guard!` before handing the request to a
    /// service that only carries the user id.
    pub fn with_checked_permission(user_id: i32, access: ConnectionAccess) -> Self {
        Self {
            user_id,
            may_read: true,
            may_write: access == ConnectionAccess::Write,
        }
    }

    pub fn user_id(&self) -> i32 {
        self.user_id
    }

    fn may(&self, access: ConnectionAccess) -> bool {
        match access {
            ConnectionAccess::Read => self.may_read,
            ConnectionAccess::Write => self.may_write,
        }
    }
}

/// Why the caller may use the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionGrant {
    /// The caller connected it.
    Owner,
    /// Someone else connected it and shared it with the team.
    Shared,
}

/// A connection [`GitProviderManager::authorize`] let the caller use.
#[derive(Clone, Debug)]
pub struct AuthorizedConnection {
    pub connection: git_provider_connections::Model,
    pub grant: ConnectionGrant,
}

/// What a caller may do through a connection, as the API reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConnectionAccessSummary {
    pub read: bool,
    pub write: bool,
}

/// Why a caller may not use a connection.
#[derive(Error, Debug)]
pub enum ConnectionAccessError {
    #[error("Git connection {connection_id} does not exist")]
    NotFound { connection_id: i32 },

    #[error("Using git connection {connection_id} requires the '{permission}' permission")]
    MissingPermission {
        connection_id: i32,
        permission: String,
    },

    #[error("Git connection {connection_id} ('{account_name}') is deactivated; activate it before using it")]
    Inactive {
        connection_id: i32,
        account_name: String,
    },

    #[error(
        "Git connection {connection_id} ('{account_name}') is {}",
        match owner {
            Some(owner) => format!("{owner}'s and is not shared. Ask {owner} to share it with the team from the connection's settings, or use a connection of your own."),
            None => "not anyone's and is not shared. Enter its token again to make it yours, or use a connection of your own.".to_string(),
        }
    )]
    NotShared {
        connection_id: i32,
        account_name: String,
        /// The Temps user who connected it, by name; `None` when nobody did.
        owner: Option<String>,
    },

    #[error("Failed to check access to git connection {connection_id}: {source}")]
    Database {
        connection_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

impl ConnectionAccessError {
    pub fn connection_id(&self) -> i32 {
        match self {
            Self::NotFound { connection_id }
            | Self::MissingPermission { connection_id, .. }
            | Self::Inactive { connection_id, .. }
            | Self::NotShared { connection_id, .. }
            | Self::Database { connection_id, .. } => *connection_id,
        }
    }
}

/// Why [`decide_connection_access`] refused, before names are looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionRefusal {
    MissingPermission(Permission),
    Inactive,
    NotShared,
}

/// The rule itself, with no I/O: whether `caller` may use `connection` for
/// `access`, and why.
pub fn decide_connection_access(
    connection: &git_provider_connections::Model,
    caller: &ConnectionCaller,
    access: ConnectionAccess,
) -> Result<ConnectionGrant, ConnectionRefusal> {
    if !caller.may(access) {
        return Err(ConnectionRefusal::MissingPermission(access.permission()));
    }
    if !connection.is_active {
        return Err(ConnectionRefusal::Inactive);
    }
    if connection.owner_id() == Some(caller.user_id) {
        return Ok(ConnectionGrant::Owner);
    }
    match connection.scope {
        GitConnectionScope::Team => Ok(ConnectionGrant::Shared),
        GitConnectionScope::Personal => Err(ConnectionRefusal::NotShared),
    }
}

/// What `caller` may do through `connection`, for the API's `access` field.
pub fn summarize_connection_access(
    connection: &git_provider_connections::Model,
    caller: &ConnectionCaller,
) -> ConnectionAccessSummary {
    ConnectionAccessSummary {
        read: decide_connection_access(connection, caller, ConnectionAccess::Read).is_ok(),
        write: decide_connection_access(connection, caller, ConnectionAccess::Write).is_ok(),
    }
}

/// Who is changing a connection's scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeChanger {
    pub user_id: i32,
    /// Whether the caller administers this Temps.
    pub is_admin: bool,
}

/// Why a scope change was refused.
#[derive(Error, Debug)]
pub enum ScopeChangeError {
    #[error("Git connection {connection_id} does not exist")]
    NotFound { connection_id: i32 },

    #[error(
        "Only the person who connected git connection {connection_id} may share it with the team"
    )]
    OnlyOwnerShares { connection_id: i32 },

    #[error("Only the person who connected git connection {connection_id}, or an administrator, may change who can use it")]
    NotOwnerOrAdmin { connection_id: i32 },

    #[error("Git connection {connection_id} has no owner, so making it personal would leave nobody able to use it or share it again")]
    NoOwner { connection_id: i32 },

    #[error("Failed to change the scope of git connection {connection_id}: {source}")]
    Database {
        connection_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
}

/// Whether `changer` may set `connection`'s scope to `scope`.
///
/// The owner switches it either way. An administrator who is not the owner
/// may only take a shared connection back to personal, never share someone
/// else's. A connection nobody owns stays shared: personal would lock
/// everyone out of it for good.
pub fn check_scope_change(
    connection: &git_provider_connections::Model,
    changer: ScopeChanger,
    scope: GitConnectionScope,
) -> Result<(), ScopeChangeError> {
    let connection_id = connection.id;
    if connection.owner_id().is_none() && scope == GitConnectionScope::Personal {
        return Err(ScopeChangeError::NoOwner { connection_id });
    }
    if connection.owner_id() == Some(changer.user_id) {
        return Ok(());
    }
    match (scope, changer.is_admin) {
        (GitConnectionScope::Personal, true) => Ok(()),
        (GitConnectionScope::Team, true) => {
            Err(ScopeChangeError::OnlyOwnerShares { connection_id })
        }
        (_, false) => Err(ScopeChangeError::NotOwnerOrAdmin { connection_id }),
    }
}

/// [`GitProviderManager::authorize`] again, inside the transaction `txn` that
/// is about to store connection `connection_id` on a project or group.
///
/// The check a request makes first is over before its write: meanwhile the
/// owner may have taken the connection back to personal, or its App may have
/// been replaced by someone's token. The connection row stays locked until
/// `txn` ends, so neither can happen between this check and the commit. Lock
/// the row being written first; changing a connection's scope or token locks
/// nothing but the connection.
pub async fn recheck_connection_access(
    txn: &sea_orm::DatabaseTransaction,
    caller: &ConnectionCaller,
    connection_id: i32,
    access: ConnectionAccess,
) -> Result<AuthorizedConnection, ConnectionAccessError> {
    authorize_on(txn, caller, connection_id, access, true).await
}

async fn authorize_on<C: sea_orm::ConnectionTrait>(
    db: &C,
    caller: &ConnectionCaller,
    connection_id: i32,
    access: ConnectionAccess,
    lock: bool,
) -> Result<AuthorizedConnection, ConnectionAccessError> {
    let database = |source| ConnectionAccessError::Database {
        connection_id,
        source,
    };
    // Checked first: a caller without the permission learns nothing about
    // the connection.
    if !caller.may(access) {
        return Err(ConnectionAccessError::MissingPermission {
            connection_id,
            permission: access.permission().to_string(),
        });
    }
    let mut query = git_provider_connections::Entity::find_by_id(connection_id);
    if lock {
        query = query.lock_shared();
    }
    let connection = query
        .one(db)
        .await
        .map_err(database)?
        .ok_or(ConnectionAccessError::NotFound { connection_id })?;
    match decide_connection_access(&connection, caller, access) {
        Ok(grant) => Ok(AuthorizedConnection { connection, grant }),
        Err(ConnectionRefusal::MissingPermission(permission)) => {
            Err(ConnectionAccessError::MissingPermission {
                connection_id,
                permission: permission.to_string(),
            })
        }
        Err(ConnectionRefusal::Inactive) => Err(ConnectionAccessError::Inactive {
            connection_id,
            account_name: connection.account_name,
        }),
        Err(ConnectionRefusal::NotShared) => {
            let owner = match connection.owner_id() {
                Some(user_id) => user_names_on(db, &[user_id])
                    .await
                    .map_err(database)?
                    .remove(&user_id)
                    .or_else(|| Some(format!("user {user_id}"))),
                None => None,
            };
            Err(ConnectionAccessError::NotShared {
                connection_id,
                account_name: connection.account_name,
                owner,
            })
        }
    }
}

async fn user_names_on<C: sea_orm::ConnectionTrait>(
    db: &C,
    user_ids: &[i32],
) -> Result<HashMap<i32, String>, sea_orm::DbErr> {
    if user_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = users::Entity::find()
        .filter(users::Column::Id.is_in(user_ids.iter().copied()))
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|user| {
            let name = if user.name.trim().is_empty() {
                user.email
            } else {
                user.name
            };
            (user.id, name)
        })
        .collect())
}

impl GitProviderManager {
    /// Let `caller` use connection `connection_id` for `access`, or say why
    /// not. Every path that acts through a connection on a caller's behalf
    /// goes through here.
    pub async fn authorize(
        &self,
        caller: &ConnectionCaller,
        connection_id: i32,
        access: ConnectionAccess,
    ) -> Result<AuthorizedConnection, ConnectionAccessError> {
        authorize_on(self.db.as_ref(), caller, connection_id, access, false).await
    }

    /// Display names of `user_ids`, in one query. A user that no longer
    /// exists is missing from the map.
    pub async fn user_names(
        &self,
        user_ids: &[i32],
    ) -> Result<HashMap<i32, String>, sea_orm::DbErr> {
        user_names_on(self.db.as_ref(), user_ids).await
    }

    /// Set who may use connection `connection_id`, under
    /// [`check_scope_change`]. Returns the connection as stored afterwards,
    /// with the scope it had.
    ///
    /// The rule is checked on the locked row: an app given a token changes
    /// owner, and the former owner must not share the new owner's token.
    pub async fn set_connection_scope(
        &self,
        changer: ScopeChanger,
        connection_id: i32,
        scope: GitConnectionScope,
    ) -> Result<(git_provider_connections::Model, GitConnectionScope), ScopeChangeError> {
        let database = |source| ScopeChangeError::Database {
            connection_id,
            source,
        };
        let txn = self.db.begin().await.map_err(database)?;
        let connection = git_provider_connections::Entity::find_by_id(connection_id)
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(database)?
            .ok_or(ScopeChangeError::NotFound { connection_id })?;
        check_scope_change(&connection, changer, scope)?;
        let previous = connection.scope;
        if previous == scope {
            return Ok((connection, previous));
        }
        let mut update: git_provider_connections::ActiveModel = connection.into();
        update.scope = Set(scope);
        update.updated_at = Set(chrono::Utc::now());
        let updated = update.update(&txn).await.map_err(database)?;
        txn.commit().await.map_err(database)?;
        info!(
            connection_id,
            user_id = changer.user_id,
            scope = %scope,
            "Changed who may use a git connection"
        );
        Ok((updated, previous))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::test_support::connection_fixture;
    use super::*;

    const OWNER: i32 = 1;
    const TEAMMATE: i32 = 2;

    fn caller(user_id: i32, may_read: bool, may_write: bool) -> ConnectionCaller {
        ConnectionCaller {
            user_id,
            may_read,
            may_write,
        }
    }

    fn connection(
        scope: GitConnectionScope,
        installation_id: Option<&str>,
    ) -> git_provider_connections::Model {
        let mut connection = connection_fixture(9, Some(OWNER));
        connection.scope = scope;
        connection.installation_id = installation_id.map(str::to_string);
        connection
    }

    /// The whole matrix: owner or not × scope × Read/Write × with or without
    /// the permission × App installation or token. The kind of credential
    /// never changes who may use it; the scope does.
    #[test]
    fn the_rule_holds_for_every_combination() {
        for installation_id in [Some("4242"), None] {
            for scope in [GitConnectionScope::Personal, GitConnectionScope::Team] {
                for user_id in [OWNER, TEAMMATE] {
                    for access in [ConnectionAccess::Read, ConnectionAccess::Write] {
                        for permitted in [true, false] {
                            let caller = match access {
                                ConnectionAccess::Read => caller(user_id, permitted, false),
                                ConnectionAccess::Write => caller(user_id, true, permitted),
                            };
                            let connection = connection(scope, installation_id);
                            let decision = decide_connection_access(&connection, &caller, access);
                            let expected = if !permitted {
                                Err(ConnectionRefusal::MissingPermission(access.permission()))
                            } else if user_id == OWNER {
                                Ok(ConnectionGrant::Owner)
                            } else if scope == GitConnectionScope::Team {
                                Ok(ConnectionGrant::Shared)
                            } else {
                                Err(ConnectionRefusal::NotShared)
                            };
                            assert_eq!(
                                decision, expected,
                                "installation {installation_id:?}, {scope}, user {user_id}, {access:?}, permitted {permitted}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_deactivated_connection_is_refused_even_to_its_owner() {
        let mut connection = connection(GitConnectionScope::Team, Some("4242"));
        connection.is_active = false;
        for user_id in [OWNER, TEAMMATE] {
            assert_eq!(
                decide_connection_access(
                    &connection,
                    &caller(user_id, true, true),
                    ConnectionAccess::Read
                ),
                Err(ConnectionRefusal::Inactive)
            );
        }
    }

    #[test]
    fn an_ownerless_connection_is_usable_only_when_shared() {
        let mut connection = connection_fixture(9, None);
        connection.scope = GitConnectionScope::Team;
        let reader = caller(TEAMMATE, true, false);
        assert_eq!(
            decide_connection_access(&connection, &reader, ConnectionAccess::Read),
            Ok(ConnectionGrant::Shared)
        );
        connection.scope = GitConnectionScope::Personal;
        assert_eq!(
            decide_connection_access(&connection, &reader, ConnectionAccess::Read),
            Err(ConnectionRefusal::NotShared)
        );
    }

    /// A GitHub App installed through its webhook is stored under the internal
    /// user, not `NULL`. Making it personal would lock everyone out for good.
    #[test]
    fn a_connection_of_the_internal_user_has_no_owner() {
        let mut connection = connection_fixture(9, Some(0));
        connection.scope = GitConnectionScope::Team;
        let admin = ScopeChanger {
            user_id: OWNER,
            is_admin: true,
        };
        assert!(matches!(
            check_scope_change(&connection, admin, GitConnectionScope::Personal),
            Err(ScopeChangeError::NoOwner { connection_id: 9 })
        ));
        assert_eq!(
            decide_connection_access(
                &connection,
                &caller(TEAMMATE, true, false),
                ConnectionAccess::Read
            ),
            Ok(ConnectionGrant::Shared)
        );
    }

    #[test]
    fn the_summary_is_what_the_caller_may_do() {
        let shared = connection(GitConnectionScope::Team, Some("4242"));
        let personal = connection(GitConnectionScope::Personal, None);
        let reader = caller(TEAMMATE, true, false);
        let writer = caller(TEAMMATE, true, true);
        assert_eq!(
            summarize_connection_access(&shared, &reader),
            ConnectionAccessSummary {
                read: true,
                write: false
            }
        );
        assert_eq!(
            summarize_connection_access(&shared, &writer),
            ConnectionAccessSummary {
                read: true,
                write: true
            }
        );
        assert_eq!(
            summarize_connection_access(&personal, &writer),
            ConnectionAccessSummary::default()
        );
        assert_eq!(
            summarize_connection_access(&personal, &caller(OWNER, true, true)),
            ConnectionAccessSummary {
                read: true,
                write: true
            }
        );
    }

    #[test]
    fn a_refusal_names_the_connection_and_who_can_share_it() {
        let message = ConnectionAccessError::NotShared {
            connection_id: 9,
            account_name: "example-account".to_string(),
            owner: Some("Ana".to_string()),
        }
        .to_string();
        assert!(message.contains("connection 9"), "{message}");
        assert!(message.contains("'example-account'"), "{message}");
        assert!(message.contains("Ask Ana to share it"), "{message}");

        let ownerless = ConnectionAccessError::NotShared {
            connection_id: 9,
            account_name: "example-account".to_string(),
            owner: None,
        }
        .to_string();
        assert!(
            ownerless.contains("is not anyone's and is not shared. Enter its token again"),
            "{ownerless}"
        );
    }

    #[test]
    fn the_owner_shares_and_unshares_and_an_admin_only_unshares() {
        let owner = ScopeChanger {
            user_id: OWNER,
            is_admin: false,
        };
        let admin = ScopeChanger {
            user_id: TEAMMATE,
            is_admin: true,
        };
        let teammate = ScopeChanger {
            user_id: TEAMMATE,
            is_admin: false,
        };
        let personal = connection(GitConnectionScope::Personal, None);
        let shared = connection(GitConnectionScope::Team, None);

        assert!(check_scope_change(&personal, owner, GitConnectionScope::Team).is_ok());
        assert!(check_scope_change(&shared, owner, GitConnectionScope::Personal).is_ok());
        assert!(check_scope_change(&shared, admin, GitConnectionScope::Personal).is_ok());
        assert!(matches!(
            check_scope_change(&personal, admin, GitConnectionScope::Team),
            Err(ScopeChangeError::OnlyOwnerShares { connection_id: 9 })
        ));
        assert!(matches!(
            check_scope_change(&shared, teammate, GitConnectionScope::Personal),
            Err(ScopeChangeError::NotOwnerOrAdmin { connection_id: 9 })
        ));
        assert!(matches!(
            check_scope_change(&personal, teammate, GitConnectionScope::Team),
            Err(ScopeChangeError::NotOwnerOrAdmin { connection_id: 9 })
        ));
    }

    #[test]
    fn an_ownerless_connection_cannot_be_made_personal() {
        let mut ownerless = connection_fixture(9, None);
        ownerless.scope = GitConnectionScope::Team;
        let admin = ScopeChanger {
            user_id: TEAMMATE,
            is_admin: true,
        };
        assert!(matches!(
            check_scope_change(&ownerless, admin, GitConnectionScope::Personal),
            Err(ScopeChangeError::NoOwner { connection_id: 9 })
        ));
    }

    #[test]
    fn a_caller_is_held_to_its_api_keys_permissions() {
        let user = users::Model {
            id: TEAMMATE,
            name: "Teammate".to_string(),
            email: "teammate@example.com".to_string(),
            ..test_user()
        };
        let reader = AuthContext::new_session(user.clone(), temps_auth::Role::Reader);
        let from_reader = ConnectionCaller::from_auth(&reader);
        assert!(from_reader.may(ConnectionAccess::Read));
        assert!(!from_reader.may(ConnectionAccess::Write));
        let member = AuthContext::new_session(user, temps_auth::Role::User);
        let from_member = ConnectionCaller::from_auth(&member);
        assert!(from_member.may(ConnectionAccess::Write));
        assert_eq!(from_member.user_id(), TEAMMATE);
    }

    /// ADR-136: an approved change runs with the approver's authority, which
    /// says nothing about the connections of whoever asked for it.
    #[test]
    fn an_approved_change_uses_its_requesters_connections_not_the_approvers() {
        let approver = AuthContext::new_session(
            users::Model {
                id: OWNER,
                ..test_user()
            },
            temps_auth::Role::Admin,
        );
        let asked_with = |permissions: &[Permission]| {
            temps_core::ApprovedChange::new(41, "change_project_source")
                .with_requested_by(Some(TEAMMATE))
                .with_requester_rights(temps_core::RequesterRights {
                    administers: false,
                    permissions: permissions.iter().map(ToString::to_string).collect(),
                })
        };
        let caller = |approved: &temps_core::ApprovedChange| {
            ConnectionCaller::from_authority(RequestAuthority::of(&approver, Some(approved)))
        };
        let approvers_own = connection_fixture(9, Some(OWNER));
        let requesters_own = connection_fixture(10, Some(TEAMMATE));

        let reader = caller(&asked_with(&[Permission::GitRepositoriesRead]));
        assert_eq!(reader.user_id(), TEAMMATE);
        assert_eq!(
            decide_connection_access(&approvers_own, &reader, ConnectionAccess::Read),
            Err(ConnectionRefusal::NotShared),
            "approving does not lend the approver's own connection"
        );
        assert_eq!(
            decide_connection_access(&requesters_own, &reader, ConnectionAccess::Read),
            Ok(ConnectionGrant::Owner)
        );
        assert_eq!(
            decide_connection_access(&requesters_own, &reader, ConnectionAccess::Write),
            Err(ConnectionRefusal::MissingPermission(
                Permission::GitRepositoriesWrite
            ))
        );

        // Nobody is recorded behind the request: nothing is theirs.
        let unnamed = temps_core::ApprovedChange::new(41, "change_project_source")
            .with_requester_rights(temps_core::RequesterRights {
                administers: true,
                permissions: vec![Permission::GitRepositoriesRead.to_string()],
            });
        let mut shared = connection_fixture(11, Some(OWNER));
        shared.scope = GitConnectionScope::Team;
        assert!(
            decide_connection_access(&shared, &caller(&unnamed), ConnectionAccess::Read).is_err()
        );

        // A request of the approver's own is theirs as before.
        let own = ConnectionCaller::from_authority(RequestAuthority::of(&approver, None));
        assert_eq!(
            decide_connection_access(&approvers_own, &own, ConnectionAccess::Write),
            Ok(ConnectionGrant::Owner)
        );
    }

    pub(crate) fn test_user() -> users::Model {
        let now = chrono::Utc::now();
        users::Model {
            id: 0,
            name: String::new(),
            email: String::new(),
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
}
