// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Direct project access: a project's owners share it with people one by
//! one, without an instance administrator.
//!
//! # Model
//!
//! People given access directly are the members of one team per project,
//! the project's *direct-access team* (`teams.project_id = project`). That
//! team holds a single `owner` grant, on its project, so each member's own
//! role decides what they may do. Keeping direct access on the team tables
//! means every reader of project access (the checker and its caches, the
//! project list filter, the ingress gate's SQL and triggers, sandboxes,
//! identical builds) handles it with no change. Callers never see the team:
//! they grant, change and revoke a *person's* role on a project.
//!
//! # Who may manage a project's access
//!
//! - An instance administrator, always.
//! - On a project with grants: whoever holds `projects:write` on it, which
//!   among the fixed roles is `admin` and `owner`. They may give, change or
//!   take away roles no higher than their own.
//! - On a project with no grants (open to everyone): its recorded creator
//!   (`project_creators`), who counts as its owner. Their first share
//!   restricts the project, so they are made an owner of it in the same
//!   transaction and cannot lock themselves out.
//!
//! Outside instance administrators, no change may leave a project without
//! an owner.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, Func, LockType};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait,
    FromQueryResult, QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use temps_auth::permissions::Permission;
use temps_entities::{
    project_creators, project_team_access, projects, team_members, teams, users, TeamRole,
};
use utoipa::{IntoParams, ToSchema};

use crate::checker::{permissions_from_grants, resolve_member_side, TeamProjectAccessChecker};
use crate::error::TeamError;
use crate::role_permissions::fixed_role_permissions;
use crate::service::{
    is_unique_violation, parse_stored_role, GrantAuthz, ResolvedAuthz, DEFAULT_PAGE_SIZE,
    MAX_PAGE_SIZE,
};

#[cfg(test)]
pub(crate) mod tests;

/// Longest email or name a lookup accepts.
const MAX_LOOKUP_LEN: usize = 320;

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// The few things anyone who may see or share a project learns about a
/// person: never their email or anything about their account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProjectUserSummary {
    pub id: i32,
    /// Display name.
    pub name: String,
}

impl From<&users::Model> for ProjectUserSummary {
    fn from(user: &users::Model) -> Self {
        Self {
            id: user.id,
            name: user.name.clone(),
        }
    }
}

/// Give one person access to a project.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantDirectAccessRequest {
    pub user_id: i32,
    /// No higher than the caller's own role on the project.
    pub role: TeamRole,
}

/// Change a person's role on a project.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateDirectAccessRequest {
    pub role: TeamRole,
}

/// Exactly one of `email` or `name`, matched exactly (case-insensitively).
#[derive(Debug, Clone, Default, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct UserLookupQuery {
    /// The person's email address.
    pub email: Option<String>,
    /// The person's display name. Refused when more than one user has it.
    pub name: Option<String>,
}

/// One person's direct access to a project.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DirectAccessResponse {
    pub project_id: i32,
    pub user: ProjectUserSummary,
    pub role: TeamRole,
    /// Who gave them access; `None` if that user no longer exists.
    pub granted_by: Option<ProjectUserSummary>,
    #[schema(example = "2026-12-07T12:15:47.609192Z")]
    pub created_at: DateTime<Utc>,
    #[schema(example = "2026-12-07T12:15:47.609192Z")]
    pub updated_at: DateTime<Utc>,
}

/// A team through which someone reaches a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProjectPersonTeam {
    pub team_id: i32,
    pub team_name: String,
    /// The role this team gives them on the project: the highest fixed role
    /// whose permissions they hold through it (their role in the team,
    /// capped by the team's grant, or what a permission plugin resolves
    /// their membership to). `None` when a plugin's custom role gives less
    /// than any fixed role.
    pub role: Option<TeamRole>,
}

/// Someone who can reach a project, and how.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ProjectPersonResponse {
    pub user: ProjectUserSummary,
    /// The highest fixed role whose permissions they hold on the project,
    /// through every grant together, as the access checker resolves them
    /// (a permission plugin's custom role included). `None` when that is
    /// less than any fixed role. Their stored direct role, for editing, is
    /// `direct_role`.
    pub role: Option<TeamRole>,
    /// Their direct access, changed and removed through
    /// `/projects/{project_id}/access/users/{user_id}`. `None` when they
    /// reach the project only through teams.
    pub direct_role: Option<TeamRole>,
    /// Who gave them direct access.
    pub granted_by: Option<ProjectUserSummary>,
    /// Teams (other than direct access) through which they reach it.
    pub teams: Vec<ProjectPersonTeam>,
    /// When they first had access.
    #[schema(example = "2026-12-07T12:15:47.609192Z")]
    pub since: DateTime<Utc>,
}

/// Who can reach a project.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ProjectPeopleResponse {
    pub project_id: i32,
    /// `false` while the project has no grant: then everyone on this Temps
    /// may reach it under their instance role, and `people` is empty.
    pub restricted: bool,
    /// Who created the project, when Temps knows it.
    pub created_by: Option<ProjectUserSummary>,
    /// Newest access first.
    pub people: Vec<ProjectPersonResponse>,
    pub total: u64,
    pub page: u64,
    pub page_size: u64,
}

/// What the caller may do on a project.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MyProjectAccessResponse {
    pub project_id: i32,
    /// Whether the project has any grant. An unrestricted project is open
    /// to everyone under their instance role.
    pub restricted: bool,
    /// The role the caller holds on the project through its grants, or
    /// `owner` as the creator of an unrestricted project. `None` when they
    /// hold none (they may still act on an unrestricted project, or as an
    /// instance administrator; see `permissions`).
    pub role: Option<TeamRole>,
    /// Every project permission the caller holds here: what their instance
    /// role allows, narrowed by their project role when the project is
    /// restricted. This is what the API enforces.
    pub permissions: Vec<String>,
    /// Whether they may give, change and take away people's access.
    pub can_manage_access: bool,
    /// Whether they created the project.
    pub is_creator: bool,
    /// Instance administrators are not limited by project roles.
    pub is_instance_admin: bool,
}

/// Who is asking, as the service needs it.
#[derive(Debug, Clone)]
pub struct AccessCaller {
    pub user_id: i32,
    pub authz: GrantAuthz,
    /// The project permissions the caller's instance role (or API key)
    /// allows, before any project role narrows them.
    pub instance_permissions: Vec<Permission>,
}

/// What a grant, role change or revocation did, for the response and the
/// audit log.
#[derive(Debug, Clone)]
pub struct DirectAccessChange {
    /// The access as it now stands; `None` after a revocation.
    pub access: Option<DirectAccessResponse>,
    pub previous_role: Option<TeamRole>,
    /// The change gave the project its first grant, restricting it.
    pub restricted_project: bool,
    /// People made owners so the restriction could not lock them out.
    pub owners_added: Vec<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectWrite {
    Create(TeamRole),
    Update(TeamRole),
    Delete,
}

impl DirectWrite {
    fn new_role(self) -> Option<TeamRole> {
        match self {
            Self::Create(role) | Self::Update(role) => Some(role),
            Self::Delete => None,
        }
    }
}

/// Position in [`TeamRole::ALL`]: lower is more powerful.
fn rank(role: TeamRole) -> usize {
    TeamRole::ALL
        .iter()
        .position(|r| *r == role)
        .unwrap_or(TeamRole::ALL.len())
}

/// The less powerful of two roles.
fn lower_role(a: TeamRole, b: TeamRole) -> TeamRole {
    if rank(a) >= rank(b) {
        a
    } else {
        b
    }
}

/// The highest fixed role whose permissions are all in `held`.
fn role_from_permissions(held: &HashSet<String>) -> Option<TeamRole> {
    TeamRole::ALL.iter().copied().find(|role| {
        fixed_role_permissions(*role)
            .iter()
            .all(|p| held.contains(&p.to_string()))
    })
}

fn owner_permission_strings() -> HashSet<String> {
    fixed_role_permissions(TeamRole::Owner)
        .iter()
        .map(|p| p.to_string())
        .collect()
}

impl UserLookupQuery {
    /// The field to match and its normalized value.
    fn validated(&self) -> Result<(&'static str, String), TeamError> {
        let email = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let name = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let (field, value) = match (email, name) {
            (Some(email), None) => ("email", email),
            (None, Some(name)) => ("name", name),
            _ => {
                return Err(TeamError::Validation {
                    message: "Look a user up by exactly one of `email` or `name`".into(),
                })
            }
        };
        if value.chars().count() > MAX_LOOKUP_LEN {
            return Err(TeamError::Validation {
                message: format!(
                    "A user lookup {field} must be at most {MAX_LOOKUP_LEN} characters"
                ),
            });
        }
        // Folded by PostgreSQL on both sides of the comparison, not here:
        // Rust and a libc collation disagree on some letters (a word-final
        // capital sigma), and one fold must apply to both.
        Ok((field, value.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

/// Grants, changes and revokes people's direct access to projects, and
/// answers who can reach a project and what the caller may do on it.
pub struct ProjectDirectAccessService {
    db: Arc<DatabaseConnection>,
    checker: Arc<TeamProjectAccessChecker>,
}

#[derive(FromQueryResult)]
struct LockedProject {
    name: String,
    slug: String,
}

#[derive(FromQueryResult)]
struct CountRow {
    total: i64,
}

#[derive(FromQueryResult)]
struct PersonPageRow {
    user_id: i32,
    since: DateTime<Utc>,
}

impl ProjectDirectAccessService {
    pub fn new(db: Arc<DatabaseConnection>, checker: Arc<TeamProjectAccessChecker>) -> Self {
        Self { db, checker }
    }

    /// The caller's project permissions, read on `conn` from `grants`.
    ///
    /// On a project with no grants nobody holds a project role, except its
    /// recorded creator, who holds `owner`.
    async fn resolve_caller<C: ConnectionTrait>(
        &self,
        conn: &C,
        caller: &AccessCaller,
        project_id: i32,
        grants: &[project_team_access::Model],
    ) -> Result<ResolvedAuthz, TeamError> {
        if caller.authz.is_instance_admin {
            return Ok(ResolvedAuthz {
                is_instance_admin: true,
                held: HashSet::new(),
            });
        }
        let held = self
            .project_held(conn, caller.user_id, project_id, grants)
            .await?
            .unwrap_or_default();
        Ok(ResolvedAuthz {
            is_instance_admin: false,
            held,
        })
    }

    /// Project permissions `user_id` holds through grants, or as the creator
    /// of an unrestricted project; `None` when the project is unrestricted
    /// and they did not create it.
    async fn project_held<C: ConnectionTrait>(
        &self,
        conn: &C,
        user_id: i32,
        project_id: i32,
        grants: &[project_team_access::Model],
    ) -> Result<Option<HashSet<String>>, TeamError> {
        if grants.is_empty() {
            return Ok(is_creator(conn, user_id, project_id)
                .await?
                .then(owner_permission_strings));
        }
        let held = permissions_from_grants(
            conn,
            self.checker.membership_resolver(),
            user_id,
            project_id,
            grants,
        )
        .await
        .map_err(|e| TeamError::PermissionResolution {
            user_id,
            project_id,
            reason: e.to_string(),
        })?;
        Ok(Some(held.into_iter().collect()))
    }

    /// What the caller may do on `project_id`.
    pub async fn my_access(
        &self,
        caller: &AccessCaller,
        project_id: i32,
    ) -> Result<MyProjectAccessResponse, TeamError> {
        let db = self.db.as_ref();
        if !projects::live_project_exists(db, project_id).await? {
            return Err(TeamError::ProjectNotFound { project_id });
        }
        let grants = project_grants(db, project_id).await?;
        let restricted = !grants.is_empty();
        let created_by = creator_of(db, project_id).await?;
        let is_creator = created_by == Some(caller.user_id);
        let held = self
            .project_held(db, caller.user_id, project_id, &grants)
            .await?;
        let role = held.as_ref().and_then(role_from_permissions);

        let bypass = caller.authz.is_instance_admin;
        let project_scoped = owner_permission_strings();
        let ceiling: HashSet<String> = caller
            .instance_permissions
            .iter()
            .map(|p| p.to_string())
            .filter(|p| project_scoped.contains(p))
            .collect();
        // What the guards allow: the instance role alone on an unrestricted
        // project or for an administrator, narrowed by the project role
        // otherwise.
        let effective: HashSet<String> = if bypass || !restricted {
            ceiling.clone()
        } else {
            held.as_ref()
                .map(|held| ceiling.intersection(held).cloned().collect())
                .unwrap_or_default()
        };
        let write = Permission::ProjectsWrite.to_string();
        let can_manage_access = ceiling.contains(&write)
            && (bypass || held.as_ref().is_some_and(|held| held.contains(&write)));

        // In the fixed roles' order, so the answer is stable.
        let permissions = fixed_role_permissions(TeamRole::Owner)
            .iter()
            .map(|p| p.to_string())
            .filter(|p| effective.contains(p))
            .collect();

        Ok(MyProjectAccessResponse {
            project_id,
            restricted,
            role,
            permissions,
            can_manage_access,
            is_creator,
            is_instance_admin: bypass,
        })
    }

    /// Who can reach `project_id`, newest access first.
    pub async fn list_people(
        &self,
        project_id: i32,
        page: Option<u64>,
        page_size: Option<u64>,
    ) -> Result<ProjectPeopleResponse, TeamError> {
        let db = self.db.as_ref();
        if !projects::live_project_exists(db, project_id).await? {
            return Err(TeamError::ProjectNotFound { project_id });
        }
        let page = temps_core::pagination::clamp_page(page);
        let page_size = page_size
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .clamp(1, MAX_PAGE_SIZE);

        let grants = project_grants(db, project_id).await?;
        let creator_id = creator_of(db, project_id).await?;

        if grants.is_empty() {
            let users = fetch_users(db, creator_id.into_iter().collect()).await?;
            return Ok(ProjectPeopleResponse {
                project_id,
                restricted: false,
                created_by: creator_id.and_then(|id| users.get(&id)).map(Into::into),
                people: Vec::new(),
                total: 0,
                page,
                page_size,
            });
        }

        let total = CountRow::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT COUNT(DISTINCT tm.user_id)::bigint AS total \
             FROM project_team_access pta \
             JOIN team_members tm ON tm.team_id = pta.team_id \
             JOIN users u ON u.id = tm.user_id \
             WHERE pta.project_id = $1 AND u.deleted_at IS NULL",
            [project_id.into()],
        ))
        .one(db)
        .await?
        .map(|row| u64::try_from(row.total).unwrap_or(0))
        .unwrap_or(0);

        let offset = (page - 1).saturating_mul(page_size);
        let page_rows = PersonPageRow::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT tm.user_id AS user_id, MIN(GREATEST(tm.created_at, pta.created_at)) AS since \
             FROM project_team_access pta \
             JOIN team_members tm ON tm.team_id = pta.team_id \
             JOIN users u ON u.id = tm.user_id \
             WHERE pta.project_id = $1 AND u.deleted_at IS NULL \
             GROUP BY tm.user_id \
             ORDER BY since DESC, tm.user_id DESC \
             LIMIT $2 OFFSET $3",
            [
                project_id.into(),
                i64::try_from(page_size).unwrap_or(i64::MAX).into(),
                i64::try_from(offset).unwrap_or(i64::MAX).into(),
            ],
        ))
        .all(db)
        .await?;

        let page_user_ids: Vec<i32> = page_rows.iter().map(|r| r.user_id).collect();
        let granted_team_ids: Vec<i32> = grants.iter().map(|g| g.team_id).collect();

        let memberships = if page_user_ids.is_empty() {
            Vec::new()
        } else {
            team_members::Entity::find()
                .filter(team_members::Column::UserId.is_in(page_user_ids.clone()))
                .filter(team_members::Column::TeamId.is_in(granted_team_ids.clone()))
                .all(db)
                .await?
        };
        let team_rows: HashMap<i32, teams::Model> = teams::Entity::find()
            .filter(teams::Column::Id.is_in(granted_team_ids))
            .all(db)
            .await?
            .into_iter()
            .map(|t| (t.id, t))
            .collect();
        let grant_roles: HashMap<i32, TeamRole> = grants
            .iter()
            .map(|g| {
                Ok((
                    g.team_id,
                    parse_stored_role("project_team_access", g.id, &g.role)?,
                ))
            })
            .collect::<Result<_, TeamError>>()?;

        let mut wanted_users: Vec<i32> = page_user_ids.clone();
        wanted_users.extend(memberships.iter().map(|m| m.added_by));
        wanted_users.extend(creator_id);
        let users = fetch_users(db, wanted_users).await?;

        let mut by_user: HashMap<i32, Vec<&team_members::Model>> = HashMap::new();
        for membership in &memberships {
            by_user
                .entry(membership.user_id)
                .or_default()
                .push(membership);
        }

        let resolver = self.checker.membership_resolver();
        let mut people = Vec::with_capacity(page_rows.len());
        for row in &page_rows {
            let Some(user) = users.get(&row.user_id) else {
                continue;
            };
            // Permissions held through every grant together, resolved as
            // the checker resolves them, so the role shown is what they can
            // actually do here.
            let mut held_all: HashSet<String> = HashSet::new();
            let mut direct_role = None;
            let mut granted_by = None;
            let mut via_teams = Vec::new();
            for membership in by_user.get(&row.user_id).into_iter().flatten() {
                let (Some(team), Some(grant_role)) = (
                    team_rows.get(&membership.team_id),
                    grant_roles.get(&membership.team_id),
                ) else {
                    continue;
                };
                let member_role =
                    parse_stored_role("team_members", membership.id, &membership.role)?;
                let grant_side = fixed_role_permissions(*grant_role);
                let member_side =
                    match resolve_member_side(resolver, membership)
                        .await
                        .map_err(|e| TeamError::PermissionResolution {
                            user_id: row.user_id,
                            project_id,
                            reason: e.to_string(),
                        })? {
                        Some(resolved) => resolved,
                        None => fixed_role_permissions(member_role),
                    };
                let held: HashSet<String> = member_side
                    .into_iter()
                    .filter(|p| grant_side.contains(p))
                    .map(|p| p.to_string())
                    .collect();
                let effective = role_from_permissions(&held);
                held_all.extend(held);
                if team.project_id == Some(project_id) {
                    // The stored role, which is what PATCH changes.
                    direct_role = Some(lower_role(member_role, *grant_role));
                    granted_by = users.get(&membership.added_by).map(Into::into);
                } else {
                    via_teams.push(ProjectPersonTeam {
                        team_id: team.id,
                        team_name: team.name.clone(),
                        role: effective,
                    });
                }
            }
            let role = role_from_permissions(&held_all);
            via_teams.sort_by_key(|t| (t.role.map_or(usize::MAX, rank), t.team_id));
            people.push(ProjectPersonResponse {
                user: user.into(),
                role,
                direct_role,
                granted_by,
                teams: via_teams,
                since: row.since,
            });
        }

        Ok(ProjectPeopleResponse {
            project_id,
            restricted: true,
            created_by: creator_id.and_then(|id| users.get(&id)).map(Into::into),
            people,
            total,
            page,
            page_size,
        })
    }

    /// Finds one person by exact email or name, for someone who may manage
    /// `project_id`'s access. Nothing else about the person is returned, and
    /// whether they exist is answered only after the caller is authorized.
    pub async fn lookup_user(
        &self,
        caller: &AccessCaller,
        project_id: i32,
        query: &UserLookupQuery,
    ) -> Result<ProjectUserSummary, TeamError> {
        let (field, value) = query.validated()?;
        let db = self.db.as_ref();
        if !projects::live_project_exists(db, project_id).await? {
            return Err(TeamError::ProjectNotFound { project_id });
        }
        let grants = project_grants(db, project_id).await?;
        let authz = self.resolve_caller(db, caller, project_id, &grants).await?;
        require_manager(&authz, project_id)?;

        let column = if field == "email" {
            users::Column::Email
        } else {
            users::Column::Name
        };
        let found = users::Entity::find()
            .filter(users::Column::DeletedAt.is_null())
            .filter(
                Expr::expr(Func::lower(Expr::col((users::Entity, column))))
                    .eq(Func::lower(Expr::val(value.clone()))),
            )
            .limit(2)
            .all(db)
            .await?;
        match found.as_slice() {
            [] => Err(TeamError::UserLookupNotFound { field, value }),
            [user] => Ok(user.into()),
            _ => Err(TeamError::UserLookupAmbiguous {
                field,
                value,
                hint: if field == "email" {
                    "an instance administrator must tell the accounts apart"
                } else {
                    "look them up by email instead"
                },
            }),
        }
    }

    /// Gives `req.user_id` direct access to `project_id`.
    pub async fn grant(
        &self,
        caller: &AccessCaller,
        project_id: i32,
        req: GrantDirectAccessRequest,
    ) -> Result<DirectAccessChange, TeamError> {
        self.write(
            caller,
            project_id,
            req.user_id,
            DirectWrite::Create(req.role),
        )
        .await
    }

    /// Changes `user_id`'s direct role on `project_id`.
    pub async fn update(
        &self,
        caller: &AccessCaller,
        project_id: i32,
        user_id: i32,
        role: TeamRole,
    ) -> Result<DirectAccessChange, TeamError> {
        self.write(caller, project_id, user_id, DirectWrite::Update(role))
            .await
    }

    /// Takes away `user_id`'s direct access to `project_id`.
    pub async fn revoke(
        &self,
        caller: &AccessCaller,
        project_id: i32,
        user_id: i32,
    ) -> Result<DirectAccessChange, TeamError> {
        self.write(caller, project_id, user_id, DirectWrite::Delete)
            .await
    }

    /// Every direct-access write, decided and applied in one transaction.
    ///
    /// The project row is locked first, so writes to one project's access
    /// run one at a time: two owners demoting each other cannot both pass
    /// the last-owner check, and two first shares cannot both create the
    /// project's direct-access team. The grants are then locked and the
    /// caller's permissions resolved from those very rows, as the team
    /// grant path does.
    async fn write(
        &self,
        caller: &AccessCaller,
        project_id: i32,
        target_user_id: i32,
        op: DirectWrite,
    ) -> Result<DirectAccessChange, TeamError> {
        let txn = self.db.begin().await?;

        let project = projects::Entity::find_by_id(project_id)
            .select_only()
            .column(projects::Column::Name)
            .column(projects::Column::Slug)
            .filter(projects::Column::IsDeleted.eq(false))
            .filter(projects::Column::DeletedAt.is_null())
            .lock(LockType::NoKeyUpdate)
            .into_model::<LockedProject>()
            .one(&txn)
            .await?
            .ok_or(TeamError::ProjectNotFound { project_id })?;

        let grants = project_team_access::Entity::find()
            .filter(project_team_access::Column::ProjectId.eq(project_id))
            .lock(LockType::Update)
            .all(&txn)
            .await?;

        let authz = self
            .resolve_caller(&txn, caller, project_id, &grants)
            .await?;
        require_manager(&authz, project_id)?;

        let team = teams::Entity::find()
            .filter(teams::Column::ProjectId.eq(project_id))
            .lock(LockType::Update)
            .one(&txn)
            .await?;
        let existing = match &team {
            Some(team) => {
                team_members::Entity::find()
                    .filter(team_members::Column::TeamId.eq(team.id))
                    .filter(team_members::Column::UserId.eq(target_user_id))
                    .lock(LockType::Update)
                    .one(&txn)
                    .await?
            }
            None => None,
        };
        let previous_role = existing
            .as_ref()
            .map(|m| parse_stored_role("team_members", m.id, &m.role))
            .transpose()?;

        match (op, previous_role) {
            (DirectWrite::Create(_), Some(_)) => {
                return Err(TeamError::DuplicateDirectAccess {
                    project_id,
                    user_id: target_user_id,
                })
            }
            (DirectWrite::Update(_) | DirectWrite::Delete, None) => {
                return Err(TeamError::DirectAccessNotFound {
                    project_id,
                    user_id: target_user_id,
                })
            }
            _ => {}
        }

        if !authz.is_instance_admin {
            // The role being given, and the role being replaced: nobody
            // changes or removes access above their own.
            if let Some(role) = op.new_role() {
                authz.check_role_ceiling(role)?;
            }
            if let Some(previous) = previous_role {
                authz.check_role_ceiling(previous)?;
            }
        }

        if matches!(op, DirectWrite::Create(_)) && !live_user_exists(&txn, target_user_id).await? {
            return Err(TeamError::UserNotFound {
                user_id: target_user_id,
            });
        }

        // Counted before the write: a change may not take a restricted
        // project's last owner away (checked below).
        let owners_before = if authz.is_instance_admin {
            0
        } else {
            count_owners(&txn, project_id).await?
        };

        let now = Utc::now();
        let restricts = grants.is_empty() && op != DirectWrite::Delete;
        let mut owners_added = Vec::new();

        let membership = match (op, existing) {
            (DirectWrite::Delete, Some(existing)) => {
                team_members::Entity::delete_by_id(existing.id)
                    .exec(&txn)
                    .await?;
                None
            }
            (op, existing) => {
                let role = op.new_role().ok_or(TeamError::DirectAccessNotFound {
                    project_id,
                    user_id: target_user_id,
                })?;
                let team = match team {
                    Some(team) => team,
                    None => {
                        create_direct_access_team(&txn, project_id, &project, caller.user_id, now)
                            .await?
                    }
                };
                if !authz.is_instance_admin && !grants.iter().any(|g| g.team_id == team.id) {
                    // Restoring the team's grant (revoked by an
                    // administrator) brings back everyone still in it, so
                    // it takes authority over each of their roles, as
                    // granting them one by one would.
                    let dormant = team_members::Entity::find()
                        .filter(team_members::Column::TeamId.eq(team.id))
                        .filter(team_members::Column::UserId.ne(target_user_id))
                        .all(&txn)
                        .await?;
                    for member in &dormant {
                        authz.check_role_ceiling(parse_stored_role(
                            "team_members",
                            member.id,
                            &member.role,
                        )?)?;
                    }
                }
                ensure_owner_grant(&txn, &grants, team.id, project_id, caller.user_id, now).await?;
                if restricts {
                    // Restricting an open project shuts out everyone not in
                    // a granted team. Its creator, and whoever is doing it,
                    // stay in as owners.
                    let mut keep: Vec<i32> = Vec::new();
                    if !authz.is_instance_admin {
                        keep.push(caller.user_id);
                    }
                    if let Some(creator) = creator_of(&txn, project_id).await? {
                        if live_user_exists(&txn, creator).await? {
                            keep.push(creator);
                        }
                    }
                    keep.sort_unstable();
                    keep.dedup();
                    keep.retain(|id| *id != target_user_id);
                    for user_id in keep {
                        let current = team_members::Entity::find()
                            .filter(team_members::Column::TeamId.eq(team.id))
                            .filter(team_members::Column::UserId.eq(user_id))
                            .one(&txn)
                            .await?;
                        match current {
                            None => {
                                insert_member(
                                    &txn,
                                    team.id,
                                    user_id,
                                    TeamRole::Owner,
                                    caller.user_id,
                                    now,
                                )
                                .await?;
                                owners_added.push(user_id);
                            }
                            // A membership left from before the project was
                            // re-opened, below owner: promoted, or the
                            // creator would restrict it with no owner.
                            Some(member) if member.role != TeamRole::Owner.to_string() => {
                                let mut active: team_members::ActiveModel = member.into();
                                active.role = Set(TeamRole::Owner.to_string());
                                active.updated_at = Set(now);
                                active.update(&txn).await?;
                                owners_added.push(user_id);
                            }
                            Some(_) => {}
                        }
                    }
                }
                Some(match existing {
                    Some(existing) => {
                        let mut active: team_members::ActiveModel = existing.into();
                        active.role = Set(role.to_string());
                        active.updated_at = Set(now);
                        active.update(&txn).await?
                    }
                    None => {
                        insert_member(&txn, team.id, target_user_id, role, caller.user_id, now)
                            .await?
                    }
                })
            }
        };

        // Only a restricted project can lock its people out. (A project an
        // administrator re-opened can still have stale direct members.)
        // Restricting it must leave an owner; changing it must not take away
        // the last one. A project an administrator restricted with no owner
        // at all can still be shared by its admins.
        let restricted_after = !grants.is_empty() || restricts;
        if !authz.is_instance_admin && restricted_after {
            let must_keep = if restricts { 1 } else { owners_before };
            check_owner_kept(&txn, project_id, must_keep).await?;
        }

        if restricts {
            temps_auth::ingress_grants::revoke_for_project(&txn, project_id)
                .await
                .map_err(|e| TeamError::IngressGrantRevocation {
                    scope: format!("project {project_id} (restricted by its first share)"),
                    reason: e.to_string(),
                })?;
        } else if previous_role.is_some() {
            // A demotion or removal can take away what an ingress login
            // grant was minted on.
            temps_auth::ingress_grants::revoke_for_user(&txn, target_user_id)
                .await
                .map_err(|e| TeamError::IngressGrantRevocation {
                    scope: format!(
                        "user {target_user_id} (direct access to project {project_id} changed)"
                    ),
                    reason: e.to_string(),
                })?;
        }

        // The response is built before the commit: a failure reading it
        // rolls the change back rather than reporting an error for a change
        // that was made (and then not audited). A soft-deleted person's
        // membership can be revoked but not changed.
        let access = match membership {
            Some(member) => {
                let users = fetch_users(&txn, vec![member.user_id, member.added_by]).await?;
                let user = users.get(&member.user_id).ok_or(TeamError::UserNotFound {
                    user_id: member.user_id,
                })?;
                Some(DirectAccessResponse {
                    project_id,
                    user: user.into(),
                    role: parse_stored_role("team_members", member.id, &member.role)?,
                    granted_by: users.get(&member.added_by).map(Into::into),
                    created_at: member.created_at,
                    updated_at: member.updated_at,
                })
            }
            None => None,
        };

        txn.commit().await?;
        // After the commit, as for team grants: the caches are not a source
        // of truth, and the write path above never consulted them.
        self.checker.invalidate_project(project_id).await;

        Ok(DirectAccessChange {
            access,
            previous_role,
            restricted_project: restricts,
            owners_added,
        })
    }
}

fn require_manager(authz: &ResolvedAuthz, project_id: i32) -> Result<(), TeamError> {
    if authz.is_instance_admin || authz.holds(&Permission::ProjectsWrite) {
        Ok(())
    } else {
        Err(TeamError::ProjectPermissionDenied {
            project_id,
            required: Permission::ProjectsWrite.to_string(),
        })
    }
}

async fn project_grants<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
) -> Result<Vec<project_team_access::Model>, TeamError> {
    Ok(project_team_access::Entity::find()
        .filter(project_team_access::Column::ProjectId.eq(project_id))
        .all(conn)
        .await?)
}

async fn creator_of<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
) -> Result<Option<i32>, TeamError> {
    Ok(project_creators::Entity::find_by_id(project_id)
        .one(conn)
        .await?
        .map(|row| row.user_id))
}

async fn is_creator<C: ConnectionTrait>(
    conn: &C,
    user_id: i32,
    project_id: i32,
) -> Result<bool, TeamError> {
    Ok(creator_of(conn, project_id).await? == Some(user_id))
}

async fn live_user_exists<C: ConnectionTrait>(conn: &C, user_id: i32) -> Result<bool, TeamError> {
    Ok(users::Entity::find_by_id(user_id)
        .filter(users::Column::DeletedAt.is_null())
        .one(conn)
        .await?
        .is_some())
}

/// Live users by id, in one query.
async fn fetch_users<C: ConnectionTrait>(
    conn: &C,
    mut ids: Vec<i32>,
) -> Result<HashMap<i32, users::Model>, TeamError> {
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(users::Entity::find()
        .filter(users::Column::Id.is_in(ids))
        .filter(users::Column::DeletedAt.is_null())
        .all(conn)
        .await?
        .into_iter()
        .map(|u| (u.id, u))
        .collect())
}

/// Refuses a change that leaves a restricted project with no owner when it
/// had one (`owners_before > 0`), so nobody is left who can manage it.
/// Shared with the team-grant routes, where demoting or revoking an owner
/// team (including a project's direct-access team) could do the same.
pub(crate) async fn check_owner_kept<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
    owners_before: i64,
) -> Result<(), TeamError> {
    if owners_before > 0 && count_owners(conn, project_id).await? == 0 {
        return Err(TeamError::LastOwner { project_id });
    }
    Ok(())
}

/// People who are owners of the project: an `owner` grant held through an
/// `owner` membership, by a live user.
pub(crate) async fn count_owners<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
) -> Result<i64, TeamError> {
    Ok(CountRow::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT COUNT(DISTINCT tm.user_id)::bigint AS total \
         FROM project_team_access pta \
         JOIN team_members tm ON tm.team_id = pta.team_id \
         JOIN users u ON u.id = tm.user_id \
         WHERE pta.project_id = $1 AND pta.role = 'owner' AND tm.role = 'owner' \
           AND u.deleted_at IS NULL",
        [project_id.into()],
    ))
    .one(conn)
    .await?
    .map(|row| row.total)
    .unwrap_or(0))
}

async fn create_direct_access_team<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
    project: &LockedProject,
    actor_user_id: i32,
    now: DateTime<Utc>,
) -> Result<teams::Model, TeamError> {
    let slug = free_direct_access_slug(conn, project_id).await?;
    let name: String = format!("{} (direct access)", project.name)
        .chars()
        .take(255)
        .collect();
    let model = teams::ActiveModel {
        name: Set(name),
        slug: Set(slug.clone()),
        description: Set(Some(format!(
            "People given access to project '{}' directly by its owners. Managed from the \
             project's access settings; its grant stays 'owner' and each member's role decides.",
            project.slug
        ))),
        created_by: Set(actor_user_id),
        project_id: Set(Some(project_id)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    match model.insert(conn).await {
        Ok(team) => Ok(team),
        // The project row is locked and the slug was free a moment ago:
        // only a team created concurrently under the same name gets here.
        Err(e) if is_unique_violation(&e) => Err(TeamError::SlugConflict { slug }),
        Err(e) => Err(TeamError::Database(e)),
    }
}

/// A slug for a project's direct-access team: `project-{id}-direct-access`,
/// or with a numeric suffix when an ordinary team already uses that name.
/// The team is found by `teams.project_id`, never by its slug.
async fn free_direct_access_slug<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
) -> Result<String, TeamError> {
    let base = format!("project-{project_id}-direct-access");
    let taken: std::collections::HashSet<String> = teams::Entity::find()
        .select_only()
        .column(teams::Column::Slug)
        .filter(teams::Column::Slug.starts_with(base.as_str()))
        .into_tuple::<String>()
        .all(conn)
        .await?
        .into_iter()
        .collect();
    if !taken.contains(&base) {
        return Ok(base);
    }
    // `taken` is finite, so one of its size + 2 candidates is free.
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !taken.contains(&candidate) {
            return Ok(candidate);
        }
        suffix += 1;
    }
}

/// Gives the direct-access team its `owner` grant if it lacks one (the
/// first share, or after an administrator revoked it).
async fn ensure_owner_grant<C: ConnectionTrait>(
    conn: &C,
    grants: &[project_team_access::Model],
    team_id: i32,
    project_id: i32,
    actor_user_id: i32,
    now: DateTime<Utc>,
) -> Result<(), TeamError> {
    if grants.iter().any(|g| g.team_id == team_id) {
        return Ok(());
    }
    project_team_access::ActiveModel {
        project_id: Set(project_id),
        team_id: Set(team_id),
        role: Set(TeamRole::Owner.to_string()),
        granted_by: Set(actor_user_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(conn)
    .await?;
    Ok(())
}

async fn insert_member<C: ConnectionTrait>(
    conn: &C,
    team_id: i32,
    user_id: i32,
    role: TeamRole,
    added_by: i32,
    now: DateTime<Utc>,
) -> Result<team_members::Model, TeamError> {
    Ok(team_members::ActiveModel {
        team_id: Set(team_id),
        user_id: Set(user_id),
        role: Set(role.to_string()),
        added_by: Set(added_by),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(conn)
    .await?)
}
