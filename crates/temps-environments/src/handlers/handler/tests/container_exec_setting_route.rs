// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! #2463: `PUT /projects/{project_id}/environments/{env_id}/settings`
//! with `container_exec_enabled`, through the router. Nothing could turn
//! container exec on, so the terminal refused every request; switching it
//! on opens a shell in the environment's containers, so it takes
//! `containers:exec` on top of `environments:write` and is audit-logged.

use super::dismiss_secret_suggestion_route::{
    app, insert_project, is_problem, test_database, untouchable_db,
};
use super::*;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use temps_entities::environments;
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

pub(super) async fn put_settings(
    app: axum::Router,
    project_id: i32,
    env_id: i32,
    body: serde_json::Value,
    auth: Option<temps_auth::AuthContext>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let uri = format!("/projects/{project_id}/environments/{env_id}/settings");
    send(app, "PUT", &uri, body, auth).await
}

/// Send `body` to a route of `app` as `auth`, and read the whole answer.
pub(super) async fn send(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: serde_json::Value,
    auth: Option<temps_auth::AuthContext>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(RequestMetadata {
        ip_address: "127.0.0.1".to_string(),
        user_agent: "container-exec-setting-test".to_string(),
        headers: HeaderMap::new(),
        visitor_id_cookie: None,
        session_id_cookie: None,
        base_url: "https://cp.example.test".to_string(),
        scheme: "https".to_string(),
        host: "cp.example.test".to_string(),
        is_secure: true,
    });
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, headers, body)
}

pub(super) async fn insert_environment(test_db: &TestDatabase, project_id: i32) -> i32 {
    environments::ActiveModel {
        project_id: Set(project_id),
        name: Set("production".to_string()),
        slug: Set("production".to_string()),
        host: Set("production.shop.example.test".to_string()),
        subdomain: Set("shop-production".to_string()),
        upstreams: Set(temps_entities::upstream_config::UpstreamList::default()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(test_db.connection())
    .await
    .unwrap()
    .id
}

pub(super) async fn stored_exec_setting(test_db: &TestDatabase, env_id: i32) -> bool {
    environments::Entity::find_by_id(env_id)
        .one(test_db.connection())
        .await
        .unwrap()
        .expect("environment row")
        .deployment_config
        .is_some_and(|config| config.container_exec_enabled)
}

#[tokio::test]
async fn without_a_token_it_is_401() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let (status, _, _) = put_settings(
        app(untouchable_db(), audit.clone(), None),
        3,
        4,
        serde_json::json!({ "container_exec_enabled": true }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(audit.serialized_operations.lock().unwrap().is_empty());
}

/// A `user` may edit the environment's settings but holds no
/// `containers:exec`, so it cannot give itself a shell. Refused before
/// anything is read or written.
#[tokio::test]
async fn an_environment_writer_without_containers_exec_cannot_turn_it_on() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let user = test_auth_context(temps_auth::Role::User);
    assert!(user.has_permission(&temps_auth::Permission::EnvironmentsWrite));

    let (status, headers, body) = put_settings(
        app(untouchable_db(), audit.clone(), None),
        3,
        4,
        serde_json::json!({ "container_exec_enabled": true }),
        Some(user),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(is_problem(&headers), "403 must be Problem Details");
    assert!(
        body.to_string().contains("containers:exec") || body.to_string().contains("ContainersExec"),
        "the refusal names the missing permission: {body}"
    );
    assert!(audit.serialized_operations.lock().unwrap().is_empty());
}

/// The setting follows the project role like the terminal it allows:
/// a deployer may save the environment's other settings, not this one.
#[tokio::test]
async fn only_a_project_admin_or_owner_changes_it() {
    use temps_entities::TeamRole;

    let caller = || {
        test_api_key_context(vec![
            Permission::EnvironmentsWrite,
            Permission::ContainersExec,
        ])
    };
    let with_role = |role| -> Option<Arc<dyn temps_core::ProjectAccessChecker>> {
        Some(Arc::new(FixedProjectPermissions(Ok(Some(
            temps_teams::fixed_role_permissions(role),
        )))))
    };
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let env_id = insert_environment(&test_db, project_id).await;
    let audit = Arc::new(RecordingAuditLogger::default());

    for (enabled, role) in [(true, TeamRole::Admin), (false, TeamRole::Owner)] {
        let (status, _, body) = put_settings(
            app(test_db.connection_arc(), audit.clone(), with_role(role)),
            project_id,
            env_id,
            serde_json::json!({ "container_exec_enabled": enabled }),
            Some(caller()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{role:?}: {body}");
        assert_eq!(stored_exec_setting(&test_db, env_id).await, enabled);
    }

    audit.serialized_operations.lock().unwrap().clear();
    let (status, headers, body) = put_settings(
        app(
            test_db.connection_arc(),
            audit.clone(),
            with_role(TeamRole::Deployer),
        ),
        project_id,
        env_id,
        serde_json::json!({ "container_exec_enabled": true }),
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(is_problem(&headers), "403 must be Problem Details");
    assert_eq!(body["title"], "Project Permission Denied", "{body}");
    assert!(body.to_string().contains("containers:exec"), "{body}");
    assert!(!stored_exec_setting(&test_db, env_id).await);
    assert!(audit.serialized_operations.lock().unwrap().is_empty());

    let (status, _, body) = put_settings(
        app(
            test_db.connection_arc(),
            audit,
            with_role(TeamRole::Deployer),
        ),
        project_id,
        env_id,
        serde_json::json!({ "session_recording_enabled": true }),
        Some(caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// An explicit `null` is the field being sent, so it takes
/// `containers:exec` like a value does. It used to deserialize as
/// "absent", skip the check, and save the other settings beside it.
#[tokio::test]
async fn sending_null_without_containers_exec_is_refused() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let user = test_auth_context(temps_auth::Role::User);
    assert!(user.has_permission(&temps_auth::Permission::EnvironmentsWrite));
    assert!(!user.has_permission(&temps_auth::Permission::ContainersExec));

    let (status, headers, body) = put_settings(
        app(untouchable_db(), audit.clone(), None),
        3,
        4,
        serde_json::json!({
            "container_exec_enabled": null,
            "session_recording_enabled": true,
        }),
        Some(user),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(is_problem(&headers), "403 must be Problem Details");
    assert!(
        body.to_string().contains("containers:exec") || body.to_string().contains("ContainersExec"),
        "the refusal names the missing permission: {body}"
    );
    assert!(audit.serialized_operations.lock().unwrap().is_empty());
}

/// With `containers:exec`, a `null` is accepted and changes nothing:
/// exec stays on, and the audit entry records no exec change.
#[tokio::test]
async fn sending_null_with_containers_exec_leaves_the_setting_unchanged() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let env_id = insert_environment(&test_db, project_id).await;
    let admin = test_auth_context(temps_auth::Role::Admin);
    assert!(admin.has_permission(&temps_auth::Permission::ContainersExec));
    let audit = Arc::new(RecordingAuditLogger::default());

    let (status, _, body) = put_settings(
        app(test_db.connection_arc(), audit.clone(), None),
        project_id,
        env_id,
        serde_json::json!({ "container_exec_enabled": true }),
        Some(admin.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(stored_exec_setting(&test_db, env_id).await);

    let (status, _, body) = put_settings(
        app(test_db.connection_arc(), audit.clone(), None),
        project_id,
        env_id,
        serde_json::json!({ "container_exec_enabled": null }),
        Some(admin),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deployment_config"]["containerExecEnabled"], true);
    assert!(
        stored_exec_setting(&test_db, env_id).await,
        "null must not turn exec off"
    );

    let operations = audit.serialized_operations.lock().unwrap().clone();
    let recorded: Vec<serde_json::Value> = operations
        .iter()
        .filter(|(operation, _)| operation == "ENVIRONMENT_SETTINGS_UPDATED")
        .map(|(_, data)| {
            serde_json::from_str::<serde_json::Value>(data).unwrap()["updated_settings"]
                ["container_exec_enabled"]
                .clone()
        })
        .collect();
    assert_eq!(
        recorded,
        vec![serde_json::json!(true), serde_json::Value::Null],
        "the null write records no exec change"
    );
}

#[tokio::test]
async fn an_admin_turns_container_exec_on_and_off_and_each_change_is_audited() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let env_id = insert_environment(&test_db, project_id).await;
    assert!(
        !stored_exec_setting(&test_db, env_id).await,
        "off by default"
    );
    let audit = Arc::new(RecordingAuditLogger::default());

    let (status, _, body) = put_settings(
        app(test_db.connection_arc(), audit.clone(), None),
        project_id,
        env_id,
        serde_json::json!({ "container_exec_enabled": true }),
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deployment_config"]["containerExecEnabled"], true);
    assert!(stored_exec_setting(&test_db, env_id).await);

    let (status, _, body) = put_settings(
        app(test_db.connection_arc(), audit.clone(), None),
        project_id,
        env_id,
        serde_json::json!({ "container_exec_enabled": false }),
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!stored_exec_setting(&test_db, env_id).await);

    let operations = audit.serialized_operations.lock().unwrap().clone();
    let recorded: Vec<serde_json::Value> = operations
        .iter()
        .filter(|(operation, _)| operation == "ENVIRONMENT_SETTINGS_UPDATED")
        .map(|(_, data)| {
            serde_json::from_str::<serde_json::Value>(data).unwrap()["updated_settings"]
                ["container_exec_enabled"]
                .clone()
        })
        .collect();
    assert_eq!(
        recorded,
        vec![serde_json::json!(true), serde_json::json!(false)]
    );
}

/// An approved save runs as the approver, who may edit the instance's
/// ceilings. They were asked about the branch, so the memory limit
/// sent along stays under the ceiling the requester is held to.
#[tokio::test]
async fn an_approved_save_stays_under_the_ceilings_of_whoever_asked() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let env_id = insert_environment(&test_db, project_id).await;
    temps_entities::settings::ActiveModel {
        id: Set(1),
        data: Set(serde_json::to_value(temps_config::AppSettings {
            tenant_resource_ceilings: temps_config::TenantResourceCeilings {
                max_memory_limit_mb: 512,
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap()),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
    }
    .insert(test_db.connection())
    .await
    .unwrap();

    for (permissions, expected, branch) in [
        (
            vec![temps_auth::Permission::EnvironmentsWrite],
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            vec![
                temps_auth::Permission::EnvironmentsWrite,
                temps_auth::Permission::SettingsWrite,
            ],
            StatusCode::OK,
            Some("release"),
        ),
    ] {
        let approved = temps_core::ApprovedChange::new(41, "change_project_source")
            .with_requested_by(Some(404))
            .with_requester_rights(temps_core::RequesterRights {
                administers: false,
                permissions: permissions.iter().map(ToString::to_string).collect(),
            });
        let (status, _, body) = put_settings(
            app(
                test_db.connection_arc(),
                Arc::new(RecordingAuditLogger::default()),
                None,
            )
            .layer(axum::Extension(approved)),
            project_id,
            env_id,
            serde_json::json!({ "branch": "release", "memory_limit": 4096 }),
            Some(test_auth_context(temps_auth::Role::Admin)),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        let stored = environments::Entity::find_by_id(env_id)
            .one(test_db.connection())
            .await
            .unwrap()
            .expect("environment row");
        assert_eq!(stored.branch.as_deref(), branch);
    }
}

/// Knows one member, `REQUESTER`, and what their project role allows.
struct RequesterRole(Result<Option<temps_entities::TeamRole>, ()>);
const REQUESTER: i32 = 404;

#[temps_core::async_trait::async_trait]
impl temps_core::ProjectAccessChecker for RequesterRole {
    async fn user_can_access_project(
        &self,
        user_id: i32,
        _project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(user_id == REQUESTER)
    }

    async fn effective_project_permissions(
        &self,
        user_id: i32,
        _project_id: i32,
    ) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
        if user_id != REQUESTER {
            return Ok(Some(Vec::new()));
        }
        match self.0 {
            Ok(role) => Ok(role.map(|role| {
                temps_teams::fixed_role_permissions(role)
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            })),
            Err(()) => Err("membership lookup failed".into()),
        }
    }
}

/// An approved save runs as the approver, an administrator who may
/// turn exec on. They were asked about the branch: whoever asked must
/// still be a project admin or owner for the exec setting beside it. A
/// save refused for that leaves the branch as it was too.
#[tokio::test]
async fn an_approved_save_turns_exec_on_only_if_whoever_asked_still_may() {
    use temps_entities::TeamRole;

    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let exec = temps_auth::Permission::ContainersExec;
    let write = temps_auth::Permission::EnvironmentsWrite;
    let on = serde_json::json!(true);
    let forbidden = StatusCode::FORBIDDEN;
    let failed = StatusCode::INTERNAL_SERVER_ERROR;

    for (case, role, held, administers, setting, expected) in [
        (
            "still admin",
            Ok(Some(TeamRole::Admin)),
            vec![write, exec],
            false,
            &on,
            StatusCode::OK,
        ),
        (
            "demoted",
            Ok(Some(TeamRole::Deployer)),
            vec![write, exec],
            false,
            &on,
            forbidden,
        ),
        (
            "demoted, null",
            Ok(Some(TeamRole::Deployer)),
            vec![write, exec],
            false,
            &serde_json::Value::Null,
            forbidden,
        ),
        (
            "no team",
            Ok(None),
            vec![write, exec],
            false,
            &on,
            StatusCode::OK,
        ),
        (
            "key without exec",
            Ok(Some(TeamRole::Owner)),
            vec![write],
            false,
            &on,
            forbidden,
        ),
        (
            "instance admin",
            Ok(Some(TeamRole::Viewer)),
            vec![write, exec],
            true,
            &on,
            StatusCode::OK,
        ),
        (
            "unreadable role",
            Err(()),
            vec![write, exec],
            false,
            &on,
            failed,
        ),
    ] {
        // Each case starts from an environment nothing was saved to.
        environments::Entity::delete_many()
            .exec(test_db.connection())
            .await
            .unwrap();
        let env_id = insert_environment(&test_db, project_id).await;
        let approved = temps_core::ApprovedChange::new(41, "change_project_source")
            .with_requested_by(Some(REQUESTER))
            .with_requester_rights(temps_core::RequesterRights {
                administers,
                permissions: held.iter().map(ToString::to_string).collect(),
            });
        let audit = Arc::new(RecordingAuditLogger::default());
        let (status, headers, body) = put_settings(
            app(
                test_db.connection_arc(),
                audit.clone(),
                Some(Arc::new(RequesterRole(role))),
            )
            .layer(axum::Extension(approved)),
            project_id,
            env_id,
            serde_json::json!({ "branch": "release", "container_exec_enabled": setting }),
            Some(test_auth_context(temps_auth::Role::Admin)),
        )
        .await;

        assert_eq!(status, expected, "{case}: {body}");
        let saved = expected == StatusCode::OK;
        let stored = environments::Entity::find_by_id(env_id)
            .one(test_db.connection())
            .await
            .unwrap()
            .expect("environment row");
        assert_eq!(stored.branch.as_deref() == Some("release"), saved, "{case}");
        assert_eq!(stored_exec_setting(&test_db, env_id).await, saved, "{case}");
        assert_eq!(
            audit.serialized_operations.lock().unwrap().is_empty(),
            !saved,
            "{case}"
        );
        if !saved {
            assert!(is_problem(&headers), "{case}: must be Problem Details");
            assert!(
                body.to_string().contains("containers:exec"),
                "{case}: {body}"
            );
        }
    }

    // A demotion leaves the rest of what they asked for to be approved.
    let env_id = environments::Entity::find()
        .one(test_db.connection())
        .await
        .unwrap()
        .expect("environment row")
        .id;
    let approved = temps_core::ApprovedChange::new(42, "change_project_source")
        .with_requested_by(Some(REQUESTER));
    let (status, _, body) = put_settings(
        app(
            test_db.connection_arc(),
            Arc::new(RecordingAuditLogger::default()),
            Some(Arc::new(RequesterRole(Ok(Some(TeamRole::Deployer))))),
        )
        .layer(axum::Extension(approved)),
        project_id,
        env_id,
        serde_json::json!({ "branch": "release" }),
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A settings save that does not mention exec leaves it as it was and
/// needs no `containers:exec`: the console resends the other fields
/// on every save.
#[tokio::test]
async fn other_settings_saves_leave_container_exec_untouched() {
    let Some(test_db) = test_database().await else {
        return;
    };
    let project_id = insert_project(&test_db).await;
    let env_id = insert_environment(&test_db, project_id).await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let (status, _, body) = put_settings(
        app(test_db.connection_arc(), audit.clone(), None),
        project_id,
        env_id,
        serde_json::json!({ "container_exec_enabled": true }),
        Some(test_auth_context(temps_auth::Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _, body) = put_settings(
        app(test_db.connection_arc(), audit.clone(), None),
        project_id,
        env_id,
        serde_json::json!({ "session_recording_enabled": true }),
        Some(test_auth_context(temps_auth::Role::User)),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(stored_exec_setting(&test_db, env_id).await);
}
