// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Direct access against a real database: the locks, the raw SQL and the
//! checker all have to agree, which a mock cannot show.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_auth::permissions::Permission;
use temps_core::ProjectAccessChecker;
use temps_entities::{project_creators, projects, team_members, teams, users, TeamRole};
use temps_test_utils::TestDatabase;

use super::*;
use crate::service::{CreateProjectAccessRequest, DefaultTeamService, TeamService};

pub(crate) struct Fixture {
    _test_db: TestDatabase,
    pub(crate) db: Arc<DatabaseConnection>,
    pub(crate) checker: Arc<TeamProjectAccessChecker>,
    pub(crate) svc: ProjectDirectAccessService,
}

pub(crate) async fn fixture() -> Option<Fixture> {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error)
            if !temps_test_utils::external_database_configured()
                && temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
        {
            println!("Docker not available, skipping: {error}");
            return None;
        }
        Err(error) => panic!("test database failed to start: {error}"),
    };
    let db = test_db.connection_arc();
    let checker = Arc::new(TeamProjectAccessChecker::new(db.clone()));
    let svc = ProjectDirectAccessService::new(db.clone(), checker.clone());
    Some(Fixture {
        _test_db: test_db,
        db,
        checker,
        svc,
    })
}

impl Fixture {
    pub(crate) async fn user(&self, name: &str) -> i32 {
        users::ActiveModel {
            name: Set(name.to_string()),
            email: Set(format!("{}@example.test", name.to_lowercase())),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert user")
        .id
    }

    async fn delete_user(&self, user_id: i32) {
        let mut user: users::ActiveModel = users::Entity::find_by_id(user_id)
            .one(self.db.as_ref())
            .await
            .expect("read user")
            .expect("user exists")
            .into();
        user.deleted_at = Set(Some(Utc::now()));
        user.update(self.db.as_ref())
            .await
            .expect("soft-delete user");
    }

    pub(crate) async fn project(&self, slug: &str, creator: Option<i32>) -> i32 {
        let project = projects::ActiveModel {
            name: Set(slug.to_string()),
            preset: Set(temps_entities::preset::Preset::Nixpacks),
            slug: Set(slug.to_string()),
            directory: Set(".".to_string()),
            main_branch: Set("main".to_string()),
            repo_name: Set("repo".to_string()),
            repo_owner: Set("owner".to_string()),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert project");
        if let Some(user_id) = creator {
            project_creators::ActiveModel {
                project_id: Set(project.id),
                user_id: Set(user_id),
                created_at: Set(Utc::now()),
            }
            .insert(self.db.as_ref())
            .await
            .expect("record creator");
        }
        project.id
    }

    /// An ordinary team granted on `project_id`, with `members`.
    async fn team_on(
        &self,
        project_id: i32,
        slug: &str,
        grant: TeamRole,
        members: &[(i32, TeamRole)],
    ) -> i32 {
        let now = Utc::now();
        let team = teams::ActiveModel {
            name: Set(slug.to_string()),
            slug: Set(slug.to_string()),
            created_by: Set(members[0].0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert team");
        for (user_id, role) in members {
            team_members::ActiveModel {
                team_id: Set(team.id),
                user_id: Set(*user_id),
                role: Set(role.to_string()),
                added_by: Set(members[0].0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(self.db.as_ref())
            .await
            .expect("insert member");
        }
        project_team_access::ActiveModel {
            project_id: Set(project_id),
            team_id: Set(team.id),
            role: Set(grant.to_string()),
            granted_by: Set(members[0].0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(self.db.as_ref())
        .await
        .expect("insert grant");
        team.id
    }

    pub(crate) async fn grant(
        &self,
        by: i32,
        project_id: i32,
        user_id: i32,
        role: TeamRole,
    ) -> Result<DirectAccessChange, TeamError> {
        self.svc
            .grant(
                &caller(by),
                project_id,
                GrantDirectAccessRequest { user_id, role },
            )
            .await
    }

    async fn role_of(&self, project_id: i32, user_id: i32) -> Option<TeamRole> {
        self.svc
            .my_access(&caller(user_id), project_id)
            .await
            .expect("my access")
            .role
    }
}

/// An ordinary signed-in user, whose instance role allows every project
/// permission (as `Role::User` allows most of them).
fn caller(user_id: i32) -> AccessCaller {
    AccessCaller {
        user_id,
        authz: GrantAuthz::project_scoped(),
        instance_permissions: fixed_role_permissions(TeamRole::Owner),
    }
}

fn instance_admin(user_id: i32) -> AccessCaller {
    AccessCaller {
        user_id,
        authz: GrantAuthz::instance_admin(),
        instance_permissions: fixed_role_permissions(TeamRole::Owner),
    }
}

#[tokio::test]
async fn the_creator_shares_an_open_project_and_stays_its_owner() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let outsider = fx.user("Outsider").await;
    let project = fx.project("app", Some(ana)).await;

    // Open, so everyone reaches it and only Ana counts as its owner.
    assert!(fx
        .checker
        .user_can_access_project(outsider, project)
        .await
        .unwrap());
    let before = fx.svc.my_access(&caller(ana), project).await.unwrap();
    assert!(!before.restricted);
    assert_eq!(before.role, Some(TeamRole::Owner));
    assert!(before.is_creator && before.can_manage_access);

    let change = fx
        .grant(ana, project, bo, TeamRole::Deployer)
        .await
        .expect("the creator may share");
    assert!(change.restricted_project);
    assert_eq!(change.owners_added, vec![ana]);
    let access = change.access.expect("access");
    assert_eq!(access.user.id, bo);
    assert_eq!(access.user.name, "Bo");
    assert_eq!(access.role, TeamRole::Deployer);
    assert_eq!(access.granted_by.map(|u| u.id), Some(ana));

    // Restricted now: Ana and Bo in, everyone else out.
    assert!(fx
        .checker
        .user_can_access_project(ana, project)
        .await
        .unwrap());
    assert!(fx
        .checker
        .user_can_access_project(bo, project)
        .await
        .unwrap());
    assert!(!fx
        .checker
        .user_can_access_project(outsider, project)
        .await
        .unwrap());
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Owner));
    assert_eq!(fx.role_of(project, bo).await, Some(TeamRole::Deployer));

    // The direct-access team is bound to the project and holds `owner`.
    let team = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    let grants = project_grants(fx.db.as_ref(), project).await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].team_id, team.id);
    assert_eq!(grants[0].role, "owner");
}

#[tokio::test]
async fn only_the_creator_may_share_an_open_project() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let other = fx.user("Other").await;
    let bo = fx.user("Bo").await;
    let project = fx.project("app", Some(ana)).await;
    let nobodys = fx.project("legacy", None).await;

    for (by, project_id) in [(other, project), (ana, nobodys), (other, nobodys)] {
        let err = fx
            .grant(by, project_id, bo, TeamRole::Viewer)
            .await
            .unwrap_err();
        assert!(
            matches!(err, TeamError::ProjectPermissionDenied { .. }),
            "user {by} on project {project_id}: {err:?}"
        );
    }
    // Nothing was restricted by the refusals.
    assert!(project_grants(fx.db.as_ref(), project)
        .await
        .unwrap()
        .is_empty());
    let mine = fx.svc.my_access(&caller(other), project).await.unwrap();
    assert_eq!(mine.role, None);
    assert!(!mine.can_manage_access && !mine.is_creator);
    // On an open project the instance role alone decides.
    assert!(mine
        .permissions
        .contains(&Permission::ProjectsWrite.to_string()));
}

#[tokio::test]
async fn owners_grant_up_to_owner_and_admins_up_to_admin() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let adam = fx.user("Adam").await;
    let olga = fx.user("Olga").await;
    let wes = fx.user("Wes").await;
    let zed = fx.user("Zed").await;
    let project = fx.project("app", Some(ana)).await;

    fx.grant(ana, project, adam, TeamRole::Admin).await.unwrap();
    fx.grant(ana, project, olga, TeamRole::Owner)
        .await
        .expect("an owner may make owners");

    fx.grant(adam, project, wes, TeamRole::Admin)
        .await
        .expect("an admin may make admins");
    let err = fx
        .grant(adam, project, zed, TeamRole::Owner)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::RoleCeilingExceeded { .. }),
        "{err:?}"
    );

    // An admin cannot touch an owner's access, nor raise themselves.
    let err = fx
        .svc
        .update(&caller(adam), project, ana, TeamRole::Viewer)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::RoleCeilingExceeded { .. }),
        "{err:?}"
    );
    let err = fx
        .svc
        .revoke(&caller(adam), project, ana)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::RoleCeilingExceeded { .. }),
        "{err:?}"
    );
    let err = fx
        .svc
        .update(&caller(adam), project, adam, TeamRole::Owner)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::RoleCeilingExceeded { .. }),
        "{err:?}"
    );

    // But may change and remove access at or below their own.
    fx.svc
        .update(&caller(adam), project, wes, TeamRole::Viewer)
        .await
        .expect("admin demotes an admin");
    fx.svc
        .revoke(&caller(adam), project, wes)
        .await
        .expect("admin removes a viewer");
    assert!(!fx
        .checker
        .user_can_access_project(wes, project)
        .await
        .unwrap());
}

#[tokio::test]
async fn deployers_and_viewers_cannot_share() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let dee = fx.user("Dee").await;
    let vic = fx.user("Vic").await;
    let new = fx.user("New").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, dee, TeamRole::Deployer)
        .await
        .unwrap();
    fx.grant(ana, project, vic, TeamRole::Viewer).await.unwrap();

    for by in [dee, vic] {
        let err = fx
            .grant(by, project, new, TeamRole::Viewer)
            .await
            .unwrap_err();
        assert!(
            matches!(err, TeamError::ProjectPermissionDenied { .. }),
            "{err:?}"
        );
        let err = fx.svc.revoke(&caller(by), project, ana).await.unwrap_err();
        assert!(
            matches!(err, TeamError::ProjectPermissionDenied { .. }),
            "{err:?}"
        );
        let mine = fx.svc.my_access(&caller(by), project).await.unwrap();
        assert!(!mine.can_manage_access);
        assert!(!mine
            .permissions
            .contains(&Permission::ProjectsWrite.to_string()));
    }
    assert_eq!(fx.role_of(project, dee).await, Some(TeamRole::Deployer));
    assert_eq!(fx.role_of(project, vic).await, Some(TeamRole::Viewer));
}

#[tokio::test]
async fn owning_one_project_gives_nothing_on_another() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let mine = fx.project("mine", Some(ana)).await;
    let theirs = fx.project("theirs", Some(bo)).await;
    fx.grant(ana, mine, bo, TeamRole::Viewer).await.unwrap();
    fx.grant(bo, theirs, fx.user("Cy").await, TeamRole::Viewer)
        .await
        .unwrap();

    let err = fx
        .grant(ana, theirs, ana, TeamRole::Owner)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::ProjectPermissionDenied { .. }),
        "{err:?}"
    );
    let err = fx
        .svc
        .lookup_user(
            &caller(ana),
            theirs,
            &UserLookupQuery {
                email: Some("bo@example.test".into()),
                name: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::ProjectPermissionDenied { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_project_always_keeps_an_owner() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let olga = fx.user("Olga").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, olga, TeamRole::Viewer)
        .await
        .unwrap();

    // Ana is the only owner: she can neither leave nor step down.
    let err = fx.svc.revoke(&caller(ana), project, ana).await.unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
    let err = fx
        .svc
        .update(&caller(ana), project, ana, TeamRole::Admin)
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Owner));

    // Sharing her own project with herself below owner would lock her out too.
    let fresh = fx.project("fresh", Some(ana)).await;
    let err = fx
        .grant(ana, fresh, ana, TeamRole::Viewer)
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
    assert!(project_grants(fx.db.as_ref(), fresh)
        .await
        .unwrap()
        .is_empty());

    // With a second owner she may go.
    fx.svc
        .update(&caller(ana), project, olga, TeamRole::Owner)
        .await
        .unwrap();
    fx.svc
        .revoke(&caller(ana), project, ana)
        .await
        .expect("another owner remains");
    assert!(!fx
        .checker
        .user_can_access_project(ana, project)
        .await
        .unwrap());

    // A soft-deleted owner does not count.
    let other = fx.project("other", Some(olga)).await;
    let gone = fx.user("Gone").await;
    fx.grant(olga, other, gone, TeamRole::Owner).await.unwrap();
    fx.delete_user(gone).await;
    let err = fx.svc.revoke(&caller(olga), other, olga).await.unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
}

#[tokio::test]
async fn instance_admins_keep_full_control() {
    let Some(fx) = fixture().await else { return };
    let root = fx.user("Root").await;
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let legacy = fx.project("legacy", None).await;
    let created = fx.project("created", Some(ana)).await;

    // No creator recorded: an administrator may still restrict it.
    let change = fx
        .svc
        .grant(
            &instance_admin(root),
            legacy,
            GrantDirectAccessRequest {
                user_id: bo,
                role: TeamRole::Viewer,
            },
        )
        .await
        .unwrap();
    assert!(change.restricted_project);
    assert!(change.owners_added.is_empty());

    // Restricting a project someone created keeps them in as its owner.
    let change = fx
        .svc
        .grant(
            &instance_admin(root),
            created,
            GrantDirectAccessRequest {
                user_id: bo,
                role: TeamRole::Viewer,
            },
        )
        .await
        .unwrap();
    assert_eq!(change.owners_added, vec![ana]);
    assert_eq!(fx.role_of(created, ana).await, Some(TeamRole::Owner));

    // Not bound by the ceiling or the last-owner rule.
    fx.svc
        .update(&instance_admin(root), created, bo, TeamRole::Owner)
        .await
        .unwrap();
    fx.svc
        .revoke(&instance_admin(root), created, ana)
        .await
        .unwrap();
    fx.svc
        .revoke(&instance_admin(root), created, bo)
        .await
        .unwrap();
    let mine = fx
        .svc
        .my_access(&instance_admin(root), created)
        .await
        .unwrap();
    assert!(mine.is_instance_admin && mine.can_manage_access);
    assert_eq!(mine.role, None);
}

#[tokio::test]
async fn grants_report_conflicts_and_missing_people() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let gone = fx.user("Gone").await;
    fx.delete_user(gone).await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Viewer).await.unwrap();

    let err = fx
        .grant(ana, project, bo, TeamRole::Admin)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::DuplicateDirectAccess { project_id, user_id } if project_id == project && user_id == bo),
        "{err:?}"
    );
    for missing in [gone, 999_999] {
        let err = fx
            .grant(ana, project, missing, TeamRole::Viewer)
            .await
            .unwrap_err();
        assert!(
            matches!(err, TeamError::UserNotFound { user_id } if user_id == missing),
            "{err:?}"
        );
    }
    let err = fx
        .svc
        .update(&caller(ana), project, gone, TeamRole::Viewer)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::DirectAccessNotFound { .. }),
        "{err:?}"
    );
    let err = fx
        .grant(ana, 999_999, bo, TeamRole::Viewer)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            TeamError::ProjectNotFound {
                project_id: 999_999
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn lookup_answers_managers_only_and_only_id_and_name() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let vic = fx.user("Vic").await;
    let bo = fx.user("Bo").await;
    fx.user("Twin").await;
    users::ActiveModel {
        name: Set("Twin".into()),
        email: Set("twin2@example.test".into()),
        ..Default::default()
    }
    .insert(fx.db.as_ref())
    .await
    .unwrap();
    let gone = fx.user("Gone").await;
    fx.delete_user(gone).await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, vic, TeamRole::Viewer).await.unwrap();

    let by_email = |email: &str| UserLookupQuery {
        email: Some(email.into()),
        name: None,
    };
    let found = fx
        .svc
        .lookup_user(&caller(ana), project, &by_email("  BO@Example.TEST "))
        .await
        .unwrap();
    assert_eq!(
        found,
        ProjectUserSummary {
            id: bo,
            name: "Bo".into()
        }
    );
    let found = fx
        .svc
        .lookup_user(
            &caller(ana),
            project,
            &UserLookupQuery {
                email: None,
                name: Some("bo".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(found.id, bo);

    // A viewer learns nothing, whether or not the person exists.
    for email in ["bo@example.test", "nobody@example.test"] {
        let err = fx
            .svc
            .lookup_user(&caller(vic), project, &by_email(email))
            .await
            .unwrap_err();
        assert!(
            matches!(err, TeamError::ProjectPermissionDenied { .. }),
            "{err:?}"
        );
    }

    for email in ["nobody@example.test", "gone@example.test", "bo@example"] {
        let err = fx
            .svc
            .lookup_user(&caller(ana), project, &by_email(email))
            .await
            .unwrap_err();
        assert!(
            matches!(err, TeamError::UserLookupNotFound { .. }),
            "{err:?}"
        );
    }
    let err = fx
        .svc
        .lookup_user(
            &caller(ana),
            project,
            &UserLookupQuery {
                email: None,
                name: Some("Twin".into()),
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::UserLookupAmbiguous { .. }),
        "{err:?}"
    );
    for query in [
        UserLookupQuery::default(),
        UserLookupQuery {
            email: Some("bo@example.test".into()),
            name: Some("Bo".into()),
        },
        by_email("   "),
        by_email(&"a".repeat(MAX_LOOKUP_LEN + 1)),
    ] {
        let err = fx
            .svc
            .lookup_user(&caller(ana), project, &query)
            .await
            .unwrap_err();
        assert!(matches!(err, TeamError::Validation { .. }), "{err:?}");
    }
}

#[tokio::test]
async fn people_list_names_everyone_with_access_and_how() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let cy = fx.user("Cy").await;
    let gone = fx.user("Gone").await;
    let project = fx.project("app", Some(ana)).await;

    let open = fx.svc.list_people(project, None, None).await.unwrap();
    assert!(!open.restricted);
    assert!(open.people.is_empty());
    assert_eq!(open.created_by.map(|u| u.name), Some("Ana".into()));

    fx.grant(ana, project, bo, TeamRole::Deployer)
        .await
        .unwrap();
    // Cy reaches it through an ordinary team capped at `viewer`, and Bo
    // through it as well as directly.
    let team = fx
        .team_on(
            project,
            "ops",
            TeamRole::Viewer,
            &[(cy, TeamRole::Admin), (bo, TeamRole::Admin)],
        )
        .await;
    fx.grant(ana, project, gone, TeamRole::Viewer)
        .await
        .unwrap();
    fx.delete_user(gone).await;

    let list = fx.svc.list_people(project, None, None).await.unwrap();
    assert!(list.restricted);
    assert_eq!(list.total, 3, "a deleted user is not listed");
    let by_id = |id: i32| {
        list.people
            .iter()
            .find(|p| p.user.id == id)
            .unwrap_or_else(|| panic!("user {id} listed"))
    };
    let a = by_id(ana);
    assert_eq!(
        (a.role, a.direct_role),
        (Some(TeamRole::Owner), Some(TeamRole::Owner))
    );
    assert_eq!(a.user.name, "Ana");
    let b = by_id(bo);
    assert_eq!(
        (b.role, b.direct_role),
        (Some(TeamRole::Deployer), Some(TeamRole::Deployer))
    );
    assert_eq!(b.granted_by.as_ref().map(|u| u.id), Some(ana));
    assert_eq!(
        b.teams,
        vec![ProjectPersonTeam {
            team_id: team,
            team_name: "ops".into(),
            role: Some(TeamRole::Viewer)
        }]
    );
    let c = by_id(cy);
    assert_eq!((c.role, c.direct_role), (Some(TeamRole::Viewer), None));

    // Paged, newest access first, with a stable total.
    let first = fx.svc.list_people(project, Some(1), Some(2)).await.unwrap();
    let second = fx.svc.list_people(project, Some(2), Some(2)).await.unwrap();
    assert_eq!((first.total, first.people.len()), (3, 2));
    assert_eq!((second.total, second.people.len()), (3, 1));
    assert_eq!(first.people[0].user.id, cy);
    let mut seen: Vec<i32> = first
        .people
        .iter()
        .chain(&second.people)
        .map(|p| p.user.id)
        .collect();
    seen.sort_unstable();
    let mut expected = vec![ana, bo, cy];
    expected.sort_unstable();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn the_team_api_keeps_a_direct_access_team_to_its_project() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let project = fx.project("app", Some(ana)).await;
    let other = fx.project("other", None).await;
    fx.grant(ana, project, bo, TeamRole::Viewer).await.unwrap();
    let team = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");

    let teams_svc = DefaultTeamService::new(fx.db.clone()).with_checker(fx.checker.clone());
    let err = teams_svc
        .grant_project_access(
            ana,
            other,
            CreateProjectAccessRequest {
                team_id: team.id,
                role: TeamRole::Viewer,
            },
            &GrantAuthz::instance_admin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::Validation { .. }), "{err:?}");
    let err = teams_svc
        .update_project_access(
            ana,
            project,
            team.id,
            TeamRole::Viewer,
            &GrantAuthz::instance_admin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::Validation { .. }), "{err:?}");

    // An administrator who revokes its grant is not undone silently, but the
    // next share puts it back.
    fx.team_on(project, "ops", TeamRole::Owner, &[(ana, TeamRole::Owner)])
        .await;
    teams_svc
        .revoke_project_access(ana, project, team.id, &GrantAuthz::instance_admin())
        .await
        .unwrap();
    assert!(!fx
        .checker
        .user_can_access_project(bo, project)
        .await
        .unwrap());
    fx.svc
        .update(&caller(ana), project, bo, TeamRole::Deployer)
        .await
        .unwrap();
    assert!(fx
        .checker
        .user_can_access_project(bo, project)
        .await
        .unwrap());
}

/// A project an administrator re-opened can still list direct members; its
/// creator may tidy them up without tripping the last-owner rule, which only
/// guards restricted projects.
#[tokio::test]
async fn a_reopened_project_can_drop_stale_direct_members() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Viewer).await.unwrap();
    let team = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    DefaultTeamService::new(fx.db.clone())
        .with_checker(fx.checker.clone())
        .revoke_project_access(ana, project, team.id, &GrantAuthz::instance_admin())
        .await
        .unwrap();

    fx.svc
        .revoke(&caller(ana), project, ana)
        .await
        .expect("an open project has nobody to lock out");
    fx.svc.revoke(&caller(ana), project, bo).await.unwrap();
    assert!(project_grants(fx.db.as_ref(), project)
        .await
        .unwrap()
        .is_empty());
}

/// The team-grant routes are open to a project's owners too; revoking the
/// direct-access team, or demoting or revoking an ordinary owner team, must
/// not leave a restricted project with nobody who can manage it.
#[tokio::test]
async fn owners_cannot_be_stripped_through_team_grants() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let olga = fx.user("Olga").await;
    let vic = fx.user("Vic").await;
    let teams_svc = DefaultTeamService::new(fx.db.clone()).with_checker(fx.checker.clone());

    // Ana owns the project directly; a viewers team keeps it restricted.
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, olga, TeamRole::Viewer)
        .await
        .unwrap();
    fx.team_on(
        project,
        "viewers",
        TeamRole::Viewer,
        &[(vic, TeamRole::Owner)],
    )
    .await;
    let direct = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    let err = teams_svc
        .revoke_project_access(ana, project, direct.id, &GrantAuthz::project_scoped())
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Owner));

    // An ordinary owner team can be neither demoted nor revoked while it
    // holds the only owner...
    let other = fx.project("other", None).await;
    let core = fx
        .team_on(other, "core", TeamRole::Owner, &[(ana, TeamRole::Owner)])
        .await;
    fx.team_on(
        other,
        "readers",
        TeamRole::Viewer,
        &[(vic, TeamRole::Owner)],
    )
    .await;
    let err = teams_svc
        .update_project_access(
            ana,
            other,
            core,
            TeamRole::Admin,
            &GrantAuthz::project_scoped(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
    let err = teams_svc
        .revoke_project_access(ana, other, core, &GrantAuthz::project_scoped())
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::LastOwner { .. }), "{err:?}");
    assert_eq!(fx.role_of(other, ana).await, Some(TeamRole::Owner));

    // ...but can once another owner remains, and an administrator always can.
    fx.team_on(other, "leads", TeamRole::Owner, &[(olga, TeamRole::Owner)])
        .await;
    teams_svc
        .revoke_project_access(ana, other, core, &GrantAuthz::project_scoped())
        .await
        .expect("Olga still owns it");
    teams_svc
        .revoke_project_access(olga, project, direct.id, &GrantAuthz::instance_admin())
        .await
        .expect("instance administrators keep full control");
}

/// A creator demoted on a project an administrator then re-opened is made
/// owner again by their next share, instead of restricting it ownerless.
#[tokio::test]
async fn sharing_a_reopened_project_makes_its_creator_owner_again() {
    let Some(fx) = fixture().await else { return };
    let root = fx.user("Root").await;
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let carl = fx.user("Carl").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Viewer).await.unwrap();
    fx.svc
        .update(&instance_admin(root), project, ana, TeamRole::Admin)
        .await
        .expect("an administrator may demote the last owner");
    let direct = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    DefaultTeamService::new(fx.db.clone())
        .with_checker(fx.checker.clone())
        .revoke_project_access(root, project, direct.id, &GrantAuthz::instance_admin())
        .await
        .unwrap();

    let change = fx
        .grant(ana, project, carl, TeamRole::Viewer)
        .await
        .expect("the creator may share the re-opened project");
    assert!(change.restricted_project);
    assert_eq!(change.owners_added, vec![ana]);
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Owner));
    assert_eq!(fx.role_of(project, carl).await, Some(TeamRole::Viewer));
}

/// A project an administrator restricted with no owner at all (only an
/// `admin` team) has no owner to lose: its admins may still share it.
#[tokio::test]
async fn a_project_restricted_without_owners_can_still_be_shared() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let project = fx.project("app", None).await;
    fx.team_on(project, "ops", TeamRole::Admin, &[(ana, TeamRole::Owner)])
        .await;
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Admin));

    fx.grant(ana, project, bo, TeamRole::Viewer)
        .await
        .expect("nothing to lose: the project had no owner");
    assert_eq!(fx.role_of(project, bo).await, Some(TeamRole::Viewer));
    fx.svc
        .revoke(&caller(ana), project, bo)
        .await
        .expect("and still none after");
}

/// Restoring a direct-access grant an administrator revoked brings back
/// everyone still in the team, so it takes authority over each of their roles.
#[tokio::test]
async fn restoring_direct_access_needs_authority_over_everyone_it_brings_back() {
    let Some(fx) = fixture().await else { return };
    let root = fx.user("Root").await;
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let carl = fx.user("Carl").await;
    let dan = fx.user("Dan").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Owner).await.unwrap();
    fx.team_on(project, "ops", TeamRole::Admin, &[(carl, TeamRole::Owner)])
        .await;
    let direct = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    DefaultTeamService::new(fx.db.clone())
        .with_checker(fx.checker.clone())
        .revoke_project_access(root, project, direct.id, &GrantAuthz::instance_admin())
        .await
        .unwrap();
    assert_eq!(fx.role_of(project, ana).await, None);

    // Carl is an admin of the project: sharing with Dan would bring Ana and
    // Bo back as owners.
    let err = fx
        .grant(carl, project, dan, TeamRole::Viewer)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::RoleCeilingExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(fx.role_of(project, ana).await, None);
    assert_eq!(fx.role_of(project, dan).await, None);

    // An instance administrator may restore it.
    fx.svc
        .grant(
            &instance_admin(root),
            project,
            GrantDirectAccessRequest {
                user_id: dan,
                role: TeamRole::Viewer,
            },
        )
        .await
        .expect("an administrator restores the team");
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Owner));
}

/// An ordinary team may already use the name a direct-access team gets; the
/// first share still works, under the next free name.
#[tokio::test]
async fn a_lookalike_team_slug_does_not_block_the_first_share() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let project = fx.project("app", Some(ana)).await;
    let elsewhere = fx.project("elsewhere", None).await;
    let lookalike = fx
        .team_on(
            elsewhere,
            &format!("project-{project}-direct-access"),
            TeamRole::Viewer,
            &[(bo, TeamRole::Viewer)],
        )
        .await;

    fx.grant(ana, project, bo, TeamRole::Viewer)
        .await
        .expect("the first share finds a free name");
    let direct = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    assert_ne!(direct.id, lookalike);
    assert_eq!(direct.slug, format!("project-{project}-direct-access-2"));
    assert_eq!(fx.role_of(project, bo).await, Some(TeamRole::Viewer));
}

/// The team-membership routes (`users:write`) cannot change a project's
/// direct members around its owner rules; instance administrators can.
#[tokio::test]
async fn direct_members_change_only_through_project_access() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let carl = fx.user("Carl").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Viewer).await.unwrap();
    let direct = teams::Entity::find()
        .filter(teams::Column::ProjectId.eq(project))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("direct-access team");
    let teams_svc = DefaultTeamService::new(fx.db.clone()).with_checker(fx.checker.clone());
    let scoped = GrantAuthz::project_scoped();

    let err = teams_svc
        .set_member_role(
            direct.id,
            ana,
            crate::service::UpdateMemberRoleRequest {
                role: TeamRole::Viewer,
            },
            &scoped,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::Validation { .. }), "{err:?}");
    let err = teams_svc
        .remove_member(direct.id, ana, &scoped)
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::Validation { .. }), "{err:?}");
    let err = teams_svc
        .add_member(
            ana,
            direct.id,
            crate::service::CreateTeamMemberRequest {
                user_id: carl,
                role: TeamRole::Owner,
            },
            &scoped,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TeamError::Validation { .. }), "{err:?}");
    assert_eq!(fx.role_of(project, ana).await, Some(TeamRole::Owner));
    assert_eq!(fx.role_of(project, carl).await, None);

    teams_svc
        .remove_member(direct.id, bo, &GrantAuthz::instance_admin())
        .await
        .expect("instance administrators keep full control");
    assert_eq!(fx.role_of(project, bo).await, None);
}

/// A failure building the answer rolls the change back: a soft-deleted
/// person's direct access can be revoked, not changed.
#[tokio::test]
async fn a_soft_deleted_person_can_be_removed_but_not_changed() {
    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Viewer).await.unwrap();
    fx.delete_user(bo).await;

    let err = fx
        .svc
        .update(&caller(ana), project, bo, TeamRole::Deployer)
        .await
        .unwrap_err();
    assert!(
        matches!(err, TeamError::UserNotFound { user_id } if user_id == bo),
        "{err:?}"
    );
    let stored = team_members::Entity::find()
        .filter(team_members::Column::UserId.eq(bo))
        .one(fx.db.as_ref())
        .await
        .unwrap()
        .expect("membership kept");
    assert_eq!(stored.role, "viewer", "the change was rolled back");

    fx.svc
        .revoke(&caller(ana), project, bo)
        .await
        .expect("a stale membership can still be removed");
}

/// A permission plugin that narrows one person's membership: the people list
/// shows what they can actually do, not the stored role's label, and keeps
/// the stored direct role for editing.
#[tokio::test]
async fn people_list_shows_roles_as_a_permission_plugin_resolves_them() {
    use temps_core::MembershipPermissionResolver;

    /// Narrows Bo's direct membership to read-only, and Cy's to nothing.
    struct Narrowing {
        bo_membership: i32,
        cy_membership: i32,
    }
    #[async_trait::async_trait]
    impl MembershipPermissionResolver for Narrowing {
        async fn membership_permissions(
            &self,
            team_member_id: i32,
        ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
            Ok(if team_member_id == self.bo_membership {
                Some(
                    fixed_role_permissions(TeamRole::Viewer)
                        .iter()
                        .map(|p| p.to_string())
                        .collect(),
                )
            } else if team_member_id == self.cy_membership {
                Some(Vec::new())
            } else {
                None
            })
        }
    }

    let Some(fx) = fixture().await else { return };
    let ana = fx.user("Ana").await;
    let bo = fx.user("Bo").await;
    let cy = fx.user("Cy").await;
    let project = fx.project("app", Some(ana)).await;
    fx.grant(ana, project, bo, TeamRole::Owner).await.unwrap();
    fx.grant(ana, project, cy, TeamRole::Deployer)
        .await
        .unwrap();
    let membership_of = |user_id: i32| {
        let db = fx.db.clone();
        async move {
            team_members::Entity::find()
                .filter(team_members::Column::UserId.eq(user_id))
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("membership")
                .id
        }
    };
    fx.checker.set_membership_resolver(Some(Arc::new(Narrowing {
        bo_membership: membership_of(bo).await,
        cy_membership: membership_of(cy).await,
    })));

    let list = fx.svc.list_people(project, None, None).await.unwrap();
    let person = |id: i32| {
        list.people
            .iter()
            .find(|p| p.user.id == id)
            .unwrap_or_else(|| panic!("user {id} listed"))
    };
    assert_eq!(
        (person(ana).role, person(ana).direct_role),
        (Some(TeamRole::Owner), Some(TeamRole::Owner)),
        "an unnarrowed membership keeps its role"
    );
    assert_eq!(
        (person(bo).role, person(bo).direct_role),
        (Some(TeamRole::Viewer), Some(TeamRole::Owner)),
        "shown as what the plugin lets them do; the stored role stays editable"
    );
    assert_eq!(
        (person(cy).role, person(cy).direct_role),
        (None, Some(TeamRole::Deployer)),
        "less than any fixed role is no role, not an overstated one"
    );
}
