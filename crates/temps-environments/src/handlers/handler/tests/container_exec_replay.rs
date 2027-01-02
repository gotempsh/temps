// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::container_exec_setting_route::{insert_environment, put_settings, stored_exec_setting};
use super::dismiss_secret_suggestion_route::{app, insert_project, test_database};
use super::*;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use temps_core::ProjectAccessChecker;
use temps_entities::{environments, project_team_access, team_members, teams, users, TeamRole};

/// Each server remembers what a member may do for a while, and only the one
/// that changes a role forgets it at once. Submitting the change is what makes
/// this server remember the requester's, so the approval reads it again.
#[tokio::test]
async fn a_demotion_on_another_server_refuses_the_held_save_here() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let db = test_db.connection();
    let project_id = insert_project(&test_db).await;
    let env_id = insert_environment(&test_db, project_id).await;
    let requester = users::ActiveModel {
        name: Set("Requester".to_string()),
        email: Set("requester@example.test".to_string()),
        email_verified: Set(true),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id;
    let now = chrono::Utc::now();
    let team_id = teams::ActiveModel {
        name: Set("Shop".to_string()),
        slug: Set("shop".to_string()),
        created_by: Set(requester),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id;
    project_team_access::ActiveModel {
        project_id: Set(project_id),
        team_id: Set(team_id),
        role: Set(TeamRole::Owner.to_string()),
        granted_by: Set(requester),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let member = team_members::ActiveModel {
        team_id: Set(team_id),
        user_id: Set(requester),
        role: Set(TeamRole::Admin.to_string()),
        added_by: Set(requester),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();

    // This server answers the submission and remembers the role.
    let here = Arc::new(temps_teams::TeamProjectAccessChecker::new(
        test_db.connection_arc(),
    ));
    let exec = temps_auth::Permission::ContainersExec.to_string();
    let remembered = || async {
        here.effective_project_permissions(requester, project_id)
            .await
            .unwrap()
            .expect("a role on the project")
            .contains(&exec)
    };
    assert!(remembered().await);

    // Another server lowers the role, which this one is not told about.
    team_members::ActiveModel {
        role: Set(TeamRole::Deployer.to_string()),
        ..member.into()
    }
    .update(db)
    .await
    .unwrap();
    assert!(remembered().await, "the premise: still cached here");

    let approved = temps_core::ApprovedChange::new(41, "change_project_source")
        .with_requested_by(Some(requester))
        .with_requester_rights(temps_core::RequesterRights {
            administers: false,
            permissions: vec![
                temps_auth::Permission::EnvironmentsWrite.to_string(),
                exec.clone(),
            ],
        });
    let (status, _, body) = put_settings(
        app(
            test_db.connection_arc(),
            Arc::new(RecordingAuditLogger::default()),
            Some(here.clone()),
        )
        .layer(axum::Extension(approved)),
        project_id,
        env_id,
        serde_json::json!({ "branch": "release", "container_exec_enabled": true }),
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!stored_exec_setting(&test_db, env_id).await);
    let stored = environments::Entity::find_by_id(env_id)
        .one(db)
        .await
        .unwrap()
        .expect("environment row");
    assert_ne!(stored.branch.as_deref(), Some("release"));
}
