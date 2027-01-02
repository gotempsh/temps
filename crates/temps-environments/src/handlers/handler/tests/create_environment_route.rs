// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::container_exec_setting_route::send;
use super::dismiss_secret_suggestion_route::{app, insert_project, is_problem, test_database};
use super::*;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use temps_entities::{environments, TeamRole};

/// An ordinary account may create environments, but in a project shared with a
/// team its role there decides: a viewer reads the project and adds nothing.
#[tokio::test]
async fn a_new_environment_takes_a_project_role_that_includes_it() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let uri = format!("/projects/{project_id}/environments");

    for (name, role, creates) in [
        ("viewer", Some(TeamRole::Viewer), false),
        ("deployer", Some(TeamRole::Deployer), true),
        ("admin", Some(TeamRole::Admin), true),
        ("owner", Some(TeamRole::Owner), true),
        // Shared with no team: the account alone decides.
        ("open", None, true),
    ] {
        let checker = FixedProjectPermissions(Ok(role.map(temps_teams::fixed_role_permissions)));
        let (status, headers, body) = send(
            app(
                test_db.connection_arc(),
                Arc::new(RecordingAuditLogger::default()),
                Some(Arc::new(checker)),
            ),
            "POST",
            &uri,
            serde_json::json!({ "name": name, "branch": "main" }),
            Some(test_auth_context(temps_auth::Role::User)),
        )
        .await;

        let stored = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::Name.eq(name))
            .count(test_db.connection())
            .await
            .unwrap();
        assert_eq!(stored, u64::from(creates), "{name}: {body}");
        if creates {
            assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
            assert!(is_problem(&headers), "403 must be Problem Details");
            assert_eq!(body["title"], "Project Permission Denied", "{body}");
            assert!(body.to_string().contains("environments:create"), "{body}");
        }
    }
}
