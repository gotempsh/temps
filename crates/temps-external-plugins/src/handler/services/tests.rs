// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests of the handlers for plugins that run as services.
use super::super::tests::{
    metadata, test_state, test_state_with_audit, user_auth, AllowSensitiveActions,
    RecordingAuditLogger, RequireSensitiveVerification,
};
use super::*;
use crate::manager::services::tests::{platform, serve_plugin, Platform, SECRET};
use axum::response::IntoResponse;
use temps_auth::permissions::Role;
use tower::ServiceExt;

/// The first page of every plugin: what a test that lists a handful
/// asks for.
pub(in crate::handler) fn all_plugins() -> axum::extract::Query<PluginServicesQuery> {
    axum::extract::Query(PluginServicesQuery::default())
}

pub(in crate::handler) fn add(
    binding: ServiceBinding,
) -> Result<Json<AddServicePlugin>, JsonRejection> {
    Ok(Json(AddServicePlugin {
        project_id: binding.project_id,
        environment_id: binding.environment_id,
        deployment_id: None,
    }))
}

/// A state on a real database whose plugin host can attach to services.
pub(in crate::handler) async fn state_on(
    platform: &Platform,
    audit: Arc<RecordingAuditLogger>,
) -> ExternalPluginsAppState {
    let service = Arc::new(ExternalPluginsService::new_empty(
        platform.config(),
        None,
        platform.db(),
    ));
    service
        .manager()
        .set_service_runtime(platform.runtime())
        .await;
    ExternalPluginsAppState {
        service,
        audit_service: audit,
        sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
    }
}

pub(in crate::handler) fn operations(audit: &RecordingAuditLogger) -> Vec<String> {
    audit.operations.lock().expect("audit lock").clone()
}

#[test]
fn service_plugin_routes_and_schemas_are_in_the_openapi_document() {
    let spec = serde_json::to_value(ExternalPluginsApiDoc::openapi()).expect("spec");
    let route = &spec["paths"]["/x/plugins/services"];
    for status in ["200", "401", "403", "500"] {
        assert!(
            route["get"]["responses"][status].is_object(),
            "GET service plugins must document {status}"
        );
    }
    for status in [
        "201", "400", "401", "403", "404", "409", "428", "500", "502", "503",
    ] {
        assert!(
            route["post"]["responses"][status].is_object(),
            "POST service plugins must document {status}"
        );
    }
    let schemas = &spec["components"]["schemas"];
    assert_eq!(
        schemas["ServicePluginState"]["enum"],
        serde_json::json!([
            "running",
            "asleep",
            "update_waiting",
            "disabled",
            "unavailable"
        ])
    );
    for schema in [
        "PluginServicesResponse",
        "ServicePluginResponse",
        "AddServicePlugin",
        "AddedServicePluginResponse",
    ] {
        assert!(schemas[schema].is_object(), "{schema}");
    }
}

#[tokio::test]
async fn service_plugin_routes_require_a_caller() {
    let state = test_state();
    for (method, body) in [
        ("GET", ""),
        ("POST", r#"{"project_id":1,"environment_id":1}"#),
    ] {
        let response = configure_routes()
            .with_state(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri("/x/plugins/services")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
    }
}

#[tokio::test]
async fn service_plugins_are_for_system_administrators_only() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = test_state_with_audit(audit.clone());
    let binding = ServiceBinding {
        project_id: 1,
        environment_id: 1,
    };

    let listed = get_plugin_services(user_auth(Role::User), State(state.clone()), all_plugins())
        .await
        .expect_err("a member cannot list service plugins")
        .into_response();
    assert_eq!(listed.status(), StatusCode::FORBIDDEN);

    let added = add_service_plugin(
        user_auth(Role::User),
        State(state),
        metadata(),
        add(binding),
    )
    .await
    .expect_err("a member cannot add a service plugin")
    .into_response();
    assert_eq!(added.status(), StatusCode::FORBIDDEN);
    assert!(operations(&audit).is_empty(), "nothing was attempted");
}

fn reserve(project_id: i32) -> Result<Json<ReservePluginService>, JsonRejection> {
    Ok(Json(ReservePluginService { project_id }))
}

#[test]
fn the_list_s_paging_and_the_reserve_route_are_in_the_openapi_document() {
    let spec = serde_json::to_value(ExternalPluginsApiDoc::openapi()).expect("spec");
    let list = &spec["paths"]["/x/plugins/services"]["get"];
    let parameters: Vec<&str> = list["parameters"]
        .as_array()
        .expect("the list takes parameters")
        .iter()
        .filter_map(|parameter| parameter["name"].as_str())
        .collect();
    for parameter in ["page", "page_size", "name", "project_id"] {
        assert!(
            parameters.contains(&parameter),
            "{parameter}: {parameters:?}"
        );
    }
    let listed = &spec["components"]["schemas"]["PluginServicesResponse"]["properties"];
    for field in ["plugins", "total", "page", "page_size"] {
        assert!(listed[field].is_object(), "{field}");
    }
    let reserve = &spec["paths"]["/x/plugins/services/reserve"]["post"];
    for status in [
        "200", "400", "401", "403", "404", "415", "422", "500", "503",
    ] {
        assert!(reserve["responses"][status].is_object(), "{status}");
    }
    assert!(
        reserve["responses"]["428"].is_null(),
        "setting a service aside takes access away: no further verification"
    );
    let release = &spec["paths"]["/x/plugins/services/release"]["post"];
    for status in ["200", "400", "401", "403", "409", "415", "422", "503"] {
        assert!(release["responses"][status].is_object(), "{status}");
    }
}

#[tokio::test]
async fn setting_a_service_aside_is_for_system_administrators_only() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = test_state_with_audit(audit.clone());

    let response = configure_routes()
        .with_state(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/x/plugins/services/reserve")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"project_id":1}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let member =
        reserve_plugin_service(user_auth(Role::User), State(state), metadata(), reserve(1))
            .await
            .expect_err("a member cannot set a service aside")
            .into_response();
    assert_eq!(member.status(), StatusCode::FORBIDDEN);

    // Giving a service back makes its tokens work again: the same rule.
    let response = configure_routes()
        .with_state(test_state_with_audit(audit.clone()))
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/x/plugins/services/release")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"project_id":1}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let member = release_plugin_service(
        user_auth(Role::User),
        State(test_state_with_audit(audit.clone())),
        metadata(),
        reserve(1),
    )
    .await
    .expect_err("a member cannot give a service back")
    .into_response();
    assert_eq!(member.status(), StatusCode::FORBIDDEN);
    assert!(operations(&audit).is_empty(), "nothing was attempted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_set_aside_for_a_plugin_has_no_working_token_from_before_its_first_start() {
    use crate::manager::services::tests::deployment_token;
    use temps_auth::{DeploymentTokenValidationError, DeploymentTokenValidationService};

    let Some(platform) = platform("setting a service aside for a plugin").await else {
        return;
    };
    // The administrator the test signs in as.
    platform.user(1).await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = state_on(&platform, audit.clone()).await;
    let admin = || user_auth(Role::PlatformAdmin);
    // A service made for a plugin, not deployed yet, and the token its
    // first deployment will be handed.
    let binding = platform.service("reports-service").await;
    const TOKEN: &str = "dt_reservedservicefixture00000000000000001";
    deployment_token(&platform, binding.project_id, TOKEN).await;
    let tokens = DeploymentTokenValidationService::new(platform.db());
    let opens = || async { tokens.validate_token(TOKEN).await };
    assert!(opens().await.is_ok(), "an ordinary service has its token");

    // A service that does not exist is not set aside, and says which.
    let error = reserve_plugin_service(admin(), State(state.clone()), metadata(), reserve(999_999))
        .await
        .expect_err("no such service");
    let refused = error.into_response();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(refused.into_body(), 1 << 20)
        .await
        .expect("problem body");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("999999")),
        "{problem}"
    );
    assert_eq!(
        operations(&audit),
        ["EXTERNAL_PLUGIN_SERVICE_RESERVE_FAILED"]
    );

    // Set aside before anything runs: the token opens nothing from the
    // container's first start, not only once the service is a plugin.
    for _ in 0..2 {
        let Json(reserved) = reserve_plugin_service(
            admin(),
            State(state.clone()),
            metadata(),
            reserve(binding.project_id),
        )
        .await
        .expect("the service is set aside, and again without complaint");
        assert_eq!(reserved.project_id, binding.project_id);
    }
    assert_eq!(
        operations(&audit)[1..],
        [
            "EXTERNAL_PLUGIN_SERVICE_RESERVED",
            "EXTERNAL_PLUGIN_SERVICE_RESERVED"
        ]
    );
    assert!(matches!(
        opens().await,
        Err(DeploymentTokenValidationError::InvalidToken)
    ));

    // The plugin's image never became live and the add is given up: the
    // service is given back, and its token works as before. Giving it
    // back twice changes nothing and is not recorded twice.
    let give_back = || {
        release_plugin_service(
            admin(),
            State(state.clone()),
            metadata(),
            reserve(binding.project_id),
        )
    };
    let Json(released) = give_back().await.expect("the service is given back");
    assert!(
        released.message.contains("no longer set aside"),
        "{released:?}"
    );
    assert!(opens().await.is_ok(), "the service has its token back");
    let Json(again) = give_back().await.expect("nothing to give back");
    assert!(again.message.contains("nothing changed"), "{again:?}");
    assert_eq!(
        operations(&audit)[3..],
        ["EXTERNAL_PLUGIN_SERVICE_RELEASED"]
    );

    // A service that is being deleted is not set aside: it cannot become
    // a plugin either.
    let gone = platform.service("gone-service").await;
    {
        use sea_orm::ConnectionTrait;
        platform
            .db()
            .execute_unprepared(&format!(
                "UPDATE projects SET is_deleted=TRUE, deleted_at=NOW() WHERE id={}",
                gone.project_id
            ))
            .await
            .expect("a service that is being deleted");
    }
    let refused = reserve_plugin_service(
        admin(),
        State(state.clone()),
        metadata(),
        reserve(gone.project_id),
    )
    .await
    .expect_err("a service that is being deleted")
    .into_response();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);

    // Set aside again, for the image that does become live.
    let Json(again) = reserve_plugin_service(
        admin(),
        State(state.clone()),
        metadata(),
        reserve(binding.project_id),
    )
    .await
    .expect("the service is set aside again");
    assert_eq!(again.project_id, binding.project_id);
    assert!(matches!(
        opens().await,
        Err(DeploymentTokenValidationError::InvalidToken)
    ));

    // It becomes the plugin: still nothing.
    let plugin = serve_plugin("reports", SECRET);
    platform.deploy(binding, plugin.port).await;
    let (status, _) = add_service_plugin(admin(), State(state.clone()), metadata(), add(binding))
        .await
        .expect("the service is added as a plugin");
    assert_eq!(status, StatusCode::CREATED);
    assert!(matches!(
        opens().await,
        Err(DeploymentTokenValidationError::InvalidToken)
    ));

    // While it is a plugin its service is not given back: removing the
    // plugin is what does that.
    let refused = give_back()
        .await
        .expect_err("the service runs a plugin")
        .into_response();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(matches!(
        opens().await,
        Err(DeploymentTokenValidationError::InvalidToken)
    ));

    // Removing the plugin releases the service: an ordinary one again.
    state
        .service
        .uninstall_plugin("reports")
        .await
        .expect("the plugin is removed");
    assert!(opens().await.is_ok(), "the service has its token back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_is_served_a_page_at_a_time_and_narrowed_to_one_plugin() {
    let Some(platform) = platform("paging the list of service plugins").await else {
        return;
    };
    platform.user(1).await;
    let state = state_on(&platform, Arc::new(RecordingAuditLogger::default())).await;
    let admin = || user_auth(Role::PlatformAdmin);
    let mut bindings = Vec::new();
    let mut running = Vec::new();
    for (name, service) in [
        ("audit", "audit-service"),
        ("exports", "exports-service"),
        ("reports", "reports-service"),
    ] {
        let plugin = serve_plugin(name, SECRET);
        let binding = platform.service(service).await;
        platform.deploy(binding, plugin.port).await;
        let (status, _) =
            add_service_plugin(admin(), State(state.clone()), metadata(), add(binding))
                .await
                .expect("a deployed plugin service is added");
        assert_eq!(status, StatusCode::CREATED);
        bindings.push(binding);
        running.push(plugin);
    }
    let list = |query: PluginServicesQuery| {
        let state = state.clone();
        async move {
            let Json(listed) =
                get_plugin_services(admin(), State(state), axum::extract::Query(query))
                    .await
                    .expect("list");
            let names: Vec<String> = listed
                .plugins
                .iter()
                .map(|plugin| plugin.name.clone())
                .collect();
            (names, listed.total, listed.page, listed.page_size)
        }
    };

    // Twenty a page unless asked, by name.
    assert_eq!(
        list(PluginServicesQuery::default()).await,
        (
            vec!["audit".into(), "exports".into(), "reports".into()],
            3,
            1,
            20
        )
    );
    let two = |page| PluginServicesQuery {
        page: Some(page),
        page_size: Some(2),
        ..Default::default()
    };
    assert_eq!(
        list(two(1)).await,
        (vec!["audit".into(), "exports".into()], 3, 1, 2)
    );
    assert_eq!(list(two(2)).await, (vec!["reports".into()], 3, 2, 2));
    assert_eq!(list(two(3)).await, (Vec::new(), 3, 3, 2));
    // Never more than a hundred, whatever is asked.
    let (_, _, _, served) = list(PluginServicesQuery {
        page_size: Some(100_000),
        ..Default::default()
    })
    .await;
    assert_eq!(served, 100);

    // One plugin, by its name or by the service it runs as.
    assert_eq!(
        list(PluginServicesQuery {
            name: Some("exports".into()),
            ..Default::default()
        })
        .await,
        (vec!["exports".into()], 1, 1, 20)
    );
    assert_eq!(
        list(PluginServicesQuery {
            project_id: Some(bindings[2].project_id),
            ..Default::default()
        })
        .await,
        (vec!["reports".into()], 1, 1, 20)
    );
    assert_eq!(
        list(PluginServicesQuery {
            name: Some("nothing-by-this-name".into()),
            ..Default::default()
        })
        .await,
        (Vec::new(), 0, 1, 20)
    );
}

#[tokio::test]
async fn adding_a_service_needs_recent_verification_before_anything_is_attempted() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let mut state = test_state_with_audit(audit.clone());
    state.sensitive_action_authorizer = Arc::new(RequireSensitiveVerification);

    let error = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state),
        metadata(),
        add(ServiceBinding {
            project_id: 1,
            environment_id: 1,
        }),
    )
    .await
    .expect_err("verification is required");

    assert_eq!(error.status_code, StatusCode::PRECONDITION_REQUIRED);
    assert!(operations(&audit).is_empty());
}

#[tokio::test]
async fn a_server_that_runs_no_services_says_so_instead_of_listing_nothing() {
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = test_state_with_audit(audit.clone());

    let Json(listed) = get_plugin_services(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        all_plugins(),
    )
    .await
    .expect("the capability is readable");
    assert!(!listed.configured);
    assert!(
        listed
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("cannot run plugins as services")),
        "{listed:?}"
    );
    assert_eq!(listed.setup_path.as_deref(), Some("/settings/plugins"));
    assert!(listed.plugins.is_empty());
    assert!(listed.retired.is_empty());

    let error = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state),
        metadata(),
        add(ServiceBinding {
            project_id: 1,
            environment_id: 1,
        }),
    )
    .await
    .expect_err("nothing to attach to");
    assert_eq!(error.status_code, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        operations(&audit),
        [
            "EXTERNAL_PLUGIN_SERVICE_ADD_REQUESTED",
            "EXTERNAL_PLUGIN_SERVICE_ADD_FAILED"
        ]
    );
}

/// What an upgrade finds on a server where an earlier version installed
/// a plugin as an executable.
#[tokio::test]
async fn a_plugin_installed_as_an_executable_is_listed_with_the_reason_until_it_is_removed() {
    let root = tempfile::tempdir().expect("tempdir");
    let config = crate::manager::ExternalPluginConfig::new(root.path().to_path_buf());
    let installation = config.plugins_dir.join("reports");
    std::fs::create_dir_all(installation.join("1.4.0-abc")).expect("release");
    std::fs::write(installation.join("1.4.0-abc/plugin"), b"binary").expect("binary");
    std::fs::write(
        installation.join("active.json"),
        br#"{"version":"1.4.0","directory":"1.4.0-abc"}"#,
    )
    .expect("active record");
    let audit = Arc::new(RecordingAuditLogger::default());
    let database = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .into_connection();
    let service = Arc::new(ExternalPluginsService::new_empty(
        config,
        None,
        Arc::new(database),
    ));
    service.manager().discover_and_start().await;
    let state = ExternalPluginsAppState {
        service,
        audit_service: audit.clone(),
        sensitive_action_authorizer: Arc::new(AllowSensitiveActions),
    };

    // It is not a plugin anyone can use: no manifest, no route.
    let Json(manifests) = list_external_plugins(user_auth(Role::User), State(state.clone())).await;
    assert!(manifests.is_empty());
    // An administrator sees it, with what to do.
    let Json(listed) = get_plugin_services(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        all_plugins(),
    )
    .await
    .expect("the listing is readable");
    assert!(listed.plugins.is_empty());
    assert_eq!(listed.retired.len(), 1);
    assert_eq!(listed.retired[0].name, "reports");
    assert_eq!(listed.retired[0].version.as_deref(), Some("1.4.0"));
    assert!(listed.retired[0]
        .reason
        .contains("Deploy the plugin as a service"));
    let body = serde_json::to_value(&listed).expect("serializable");
    assert_eq!(body["retired"][0]["name"], "reports");

    // Removing it is audited and keeps what it stored.
    let Json(removed) = uninstall_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        Path("reports".to_string()),
    )
    .await
    .expect("an installed executable can be removed");
    assert_eq!(removed.name, "reports");
    assert!(removed.data_preserved);
    assert_eq!(
        operations(&audit),
        [
            "EXTERNAL_PLUGIN_UNINSTALL_REQUESTED",
            "EXTERNAL_PLUGIN_UNINSTALLED"
        ]
    );
    assert!(installation.join("1.4.0-abc/plugin").is_file());
    let Json(after) =
        get_plugin_services(user_auth(Role::PlatformAdmin), State(state), all_plugins())
            .await
            .expect("the listing is readable");
    assert!(after.retired.is_empty());
}

#[tokio::test]
async fn an_unreadable_request_is_explained_as_problem_details() {
    let state = test_state();
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/x/plugins/services")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"project_id":"reports"}"#))
        .expect("request");
    request
        .extensions_mut()
        .insert(user_auth(Role::PlatformAdmin).0);
    request.extensions_mut().insert(metadata().0);

    let response = configure_routes()
        .with_state(state)
        .oneshot(request)
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json")
    );
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    assert_eq!(problem["title"], "Invalid Service Plugin Request");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("project_id")),
        "{problem}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_administrator_adds_a_service_sees_it_running_and_removes_it() {
    let Some(platform) = platform("adding a service as a plugin over the API").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let deployment_id = platform.deploy(binding, plugin.port).await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = state_on(&platform, audit.clone()).await;

    let (status, Json(added)) = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        add(binding),
    )
    .await
    .expect("a deployed plugin service is added");

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(added.name, "reports");
    assert_eq!(added.version, "1.0.0");
    assert_eq!(added.display_name.as_deref(), Some("Reports"));
    assert_eq!(
        operations(&audit),
        [
            "EXTERNAL_PLUGIN_SERVICE_ADD_REQUESTED",
            "EXTERNAL_PLUGIN_SERVICE_ADDED"
        ]
    );

    let Json(listed) = get_plugin_services(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        all_plugins(),
    )
    .await
    .expect("list");
    assert!(listed.configured);
    assert_eq!(listed.reason, None);
    assert_eq!(listed.plugins.len(), 1);
    let listed = &listed.plugins[0];
    assert_eq!(listed.name, "reports");
    assert_eq!(listed.state, ServicePluginState::Running);
    assert_eq!(listed.project_id, Some(binding.project_id));
    assert_eq!(listed.environment_id, Some(binding.environment_id));
    assert_eq!(listed.service_name.as_deref(), Some("reports-service"));
    assert_eq!(listed.environment_name.as_deref(), Some("production"));
    assert_eq!(listed.deployment_id, Some(deployment_id));
    assert!(!listed.stops_when_idle);
    // A service an administrator adds is a community plugin, and one
    // with nothing linked to its service has no storage of its own.
    assert_eq!(listed.tier, crate::tier::PluginTier::Community);
    assert!(listed.own_storage.is_empty());
    assert_eq!(
        serde_json::to_value(listed).expect("json")["tier"],
        serde_json::json!("community")
    );

    // A database linked to the plugin's service is the plugin's own.
    let db = platform.db();
    use sea_orm::ConnectionTrait;
    db.execute_unprepared(&format!(
        "WITH store AS (INSERT INTO external_services (name, service_type, status, created_at, updated_at) \
             VALUES ('reports-db', 'postgres', 'running', NOW(), NOW()) RETURNING id) \
         INSERT INTO project_services (project_id, service_id, database_provisioning_mode, env_aliases, created_at, updated_at) \
             SELECT {}, id, 'project_environment', '{{}}'::jsonb, NOW(), NOW() FROM store",
        binding.project_id
    ))
    .await
    .expect("link a database to the plugin's service");
    let Json(with_storage) = get_plugin_services(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        all_plugins(),
    )
    .await
    .expect("list");
    assert_eq!(with_storage.plugins[0].own_storage, ["reports-db"]);

    // Removing the plugin revokes it and leaves the service alone.
    state
        .service
        .uninstall_plugin("reports")
        .await
        .expect("remove the plugin");
    assert_eq!(
        platform.stored("reports").await.map(|row| row.4),
        Some(false),
        "the plugin's actor is revoked"
    );
    let Json(after) = get_plugin_services(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        all_plugins(),
    )
    .await
    .expect("list");
    assert!(after.plugins.is_empty());
    let response = reqwest::get(format!(
        "http://127.0.0.1:{}{}",
        plugin.port,
        temps_plugin_protocol::PLUGIN_HELLO_PATH
    ))
    .await
    .expect("the service still answers");
    assert_eq!(
        response.status().as_u16(),
        401,
        "the service keeps running and still asks for the instance's secret"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_permission_screen_shows_what_a_plugin_asks_for_and_narrows_what_it_may_change() {
    use super::super::{get_plugin_grants, put_plugin_grants};
    use crate::grants::PluginGrantConfig;
    use crate::scope::PluginWriteArea;
    use temps_plugin_protocol::channel::PluginHostPermission;

    let Some(platform) = platform("choosing what a plugin may change over the API").await else {
        return;
    };
    let plugin = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    platform.deploy(binding, plugin.port).await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = state_on(&platform, audit.clone()).await;
    let (status, _) = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        add(binding),
    )
    .await
    .expect("a deployed plugin service is added");
    assert_eq!(status, StatusCode::CREATED);

    // A plugin that was just added asks for things and has none of them.
    let Json(asked) = get_plugin_grants(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        Path("reports".to_string()),
    )
    .await
    .expect("the permission screen");
    assert!(asked
        .requested_permissions
        .contains(&PluginHostPermission::ApiWrite));
    assert!(asked.permissions.is_empty());
    assert!(asked.write_areas.is_empty());
    assert_eq!(asked.write_project_ids, None);
    assert_eq!(asked.public_paths, ["/hooks/*"]);
    assert_eq!(asked.events, ["deployment.succeeded"]);
    assert_eq!(asked.outbound_network.profile, "open");
    assert_eq!(
        asked.outbound_network.settings_path,
        "/settings/network-policy"
    );

    let save = |config: PluginGrantConfig| {
        put_plugin_grants(
            user_auth(Role::PlatformAdmin),
            State(state.clone()),
            metadata(),
            Path("reports".to_string()),
            Json(super::super::PluginGrantsUpdate {
                config,
                revision: None,
            }),
        )
    };
    let writing = |areas: &[PluginWriteArea], projects: Option<Vec<i32>>| PluginGrantConfig {
        permissions: vec![PluginHostPermission::ApiWrite],
        write_areas: areas.to_vec(),
        write_project_ids: projects,
        ..Default::default()
    };

    // What may change cannot be chosen without the permission to change.
    let problem = save(PluginGrantConfig {
        write_areas: vec![PluginWriteArea::Deployments],
        ..Default::default()
    })
    .await
    .expect_err("areas without api_write");
    assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(problem.into_response().into_body(), usize::MAX)
        .await
        .expect("problem body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    assert_eq!(body["title"], "Invalid Plugin Grants");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("api_write")),
        "{body}"
    );

    for (config, why) in [
        (
            writing(
                &[PluginWriteArea::Deployments, PluginWriteArea::Deployments],
                None,
            ),
            "an area listed twice",
        ),
        (
            writing(&[PluginWriteArea::Deployments], Some(Vec::new())),
            "an empty project limit",
        ),
        (
            writing(&[PluginWriteArea::Deployments], Some(vec![i32::MAX])),
            "a project that does not exist",
        ),
    ] {
        let problem = save(config).await.expect_err(why);
        assert_eq!(problem.status_code, StatusCode::BAD_REQUEST, "{why}");
    }
    let unknown = save(writing(
        &[PluginWriteArea::Deployments],
        Some(vec![i32::MAX]),
    ))
    .await
    .expect_err("a project that does not exist");
    let body = axum::body::to_bytes(unknown.into_response().into_body(), usize::MAX)
        .await
        .expect("problem body");
    let body: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains(&i32::MAX.to_string())),
        "the refusal names the missing project: {body}"
    );

    // A project that is being deleted is still a row, and no longer a
    // project a limit can name.
    let gone = platform.service("gone-service").await;
    {
        use sea_orm::ConnectionTrait;
        platform
            .db()
            .execute_unprepared(&format!(
                "UPDATE projects SET is_deleted=TRUE, deleted_at=NOW() WHERE id={}",
                gone.project_id
            ))
            .await
            .expect("a project that is being deleted");
    }
    let problem = save(writing(
        &[PluginWriteArea::Deployments],
        Some(vec![gone.project_id]),
    ))
    .await
    .expect_err("a project that is being deleted");
    assert_eq!(problem.status_code, StatusCode::BAD_REQUEST);

    // Deployments only, and only in the plugin's own project.
    let Json(saved) = save(writing(
        &[PluginWriteArea::Deployments],
        Some(vec![binding.project_id]),
    ))
    .await
    .expect("a narrowed write permission is saved");
    assert_eq!(saved.permissions, [PluginHostPermission::ApiWrite]);
    assert_eq!(saved.write_areas, [PluginWriteArea::Deployments]);
    assert_eq!(saved.write_project_ids, Some(vec![binding.project_id]));
    let json = serde_json::to_value(&saved).expect("json");
    assert_eq!(json["write_areas"], serde_json::json!(["deployments"]));
    assert!(operations(&audit).contains(&"EXTERNAL_PLUGIN_GRANTS_CHANGED".to_string()));

    // The environment's network policy is what the screen reports.
    use sea_orm::ConnectionTrait;
    platform
        .db()
        .execute_unprepared(&format!(
            "INSERT INTO network_policy_profiles (subject_kind, subject_id, egress) \
             VALUES ('deployment', {}, 'none')",
            binding.environment_id
        ))
        .await
        .expect("a network policy for the plugin's environment");
    let Json(closed) = get_plugin_grants(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        Path("reports".to_string()),
    )
    .await
    .expect("the permission screen");
    assert_eq!(closed.outbound_network.profile, "none");
    assert!(closed.outbound_network.detail.contains("cannot connect"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_is_added_only_at_the_deployment_that_was_named() {
    let Some(platform) = platform("adding a service at a named deployment").await else {
        return;
    };
    let first = serve_plugin("reports", SECRET);
    let binding = platform.service("reports-service").await;
    let watched = platform.deploy(binding, first.port).await;
    // Another deployment becomes current before the service is added.
    let second = serve_plugin("reports", SECRET);
    let current = platform.deploy(binding, second.port).await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = state_on(&platform, audit.clone()).await;
    let naming = |deployment_id| {
        Ok(Json(AddServicePlugin {
            project_id: binding.project_id,
            environment_id: binding.environment_id,
            deployment_id: Some(deployment_id),
        }))
    };

    let error = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        naming(watched),
    )
    .await
    .expect_err("the service runs another deployment");
    assert_eq!(error.status_code, StatusCode::CONFLICT);
    let body = axum::body::to_bytes(error.into_response().into_body(), 1 << 20)
        .await
        .expect("body");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    assert_eq!(problem["title"], "Service Runs Another Deployment");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail
                .contains(&format!("deployment {current}, not deployment {watched}"))),
        "{problem}"
    );
    let Json(listed) = get_plugin_services(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        all_plugins(),
    )
    .await
    .expect("list");
    assert!(listed.plugins.is_empty(), "nothing was added");

    let (status, Json(added)) = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        naming(current),
    )
    .await
    .expect("the deployment that runs is added");
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(added.name, "reports");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_is_not_a_plugin_is_refused_with_a_reason_and_an_audit_entry() {
    let Some(platform) = platform("refusing a service over the API").await else {
        return;
    };
    let binding = platform.service("reports-service").await;
    let audit = Arc::new(RecordingAuditLogger::default());
    let state = state_on(&platform, audit.clone()).await;

    // Not deployed yet.
    let error = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        add(binding),
    )
    .await
    .expect_err("nothing is deployed");
    assert_eq!(error.status_code, StatusCode::CONFLICT);

    // A service that does not exist: the detail names the id.
    let error = add_service_plugin(
        user_auth(Role::PlatformAdmin),
        State(state.clone()),
        metadata(),
        add(ServiceBinding {
            project_id: 987_654,
            environment_id: 1,
        }),
    )
    .await
    .expect_err("no such service");
    assert_eq!(error.status_code, StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(error.into_response().into_body(), 1 << 20)
        .await
        .expect("body");
    let problem: serde_json::Value = serde_json::from_slice(&body).expect("problem json");
    assert_eq!(problem["title"], "Service Not Found");
    assert!(
        problem["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("987654")),
        "{problem}"
    );

    assert_eq!(
        operations(&audit),
        [
            "EXTERNAL_PLUGIN_SERVICE_ADD_REQUESTED",
            "EXTERNAL_PLUGIN_SERVICE_ADD_FAILED",
            "EXTERNAL_PLUGIN_SERVICE_ADD_REQUESTED",
            "EXTERNAL_PLUGIN_SERVICE_ADD_FAILED"
        ]
    );
    assert_eq!(platform.stored("reports").await, None);
}
