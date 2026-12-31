// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::super::tests::{planned, test_engine, STACK_APP};
use super::super::*;

/// A taken name is known before a project is created that a failed run
/// would leave behind: a chosen one, a derived one, and one that is free
/// itself but whose container another service has.
#[tokio::test]
async fn a_taken_database_name_refuses_the_plan() {
    let db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping the database name test: no test database: {error}");
            return;
        }
        Err(error) => panic!("test database setup failed: {error}"),
    };
    let conn = db.connection_arc();
    let Some((project_service, git)) =
        crate::repository::tests::project_service(conn.clone()).await
    else {
        eprintln!("Docker client unavailable, skipping database name test");
        return;
    };
    let Some(engine) = test_engine(&conn, project_service, git) else {
        eprintln!("Docker client unavailable, skipping database name test");
        return;
    };
    for (name, topology) in [
        ("orders", "cluster"),
        ("stack-app-postgres", "standalone"),
        ("shop-postgres", "standalone"),
    ] {
        temps_entities::external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("postgres".to_string()),
            status: Set("running".to_string()),
            topology: Set(topology.to_string()),
            ..Default::default()
        }
        .insert(conn.as_ref())
        .await
        .expect("insert a service");
    }
    let template: ProjectTemplate = yaml_serde::from_str(STACK_APP).expect("template");
    let services = planned(&template);
    let mut plan = InstantiationPlan {
        template,
        carries_release: true,
        provenance: None,
        target: PlannedTarget::NoProject,
        fork: None,
        repository: None,
        follow_repository: false,
        databases: Vec::new(),
        services,
        storage_claim_ids: Vec::new(),
        group_id: None,
        steps: Vec::new(),
    };
    let database = |name: Option<&str>| {
        vec![PlannedDatabase {
            database_type: "postgres".to_string(),
            choice: DatabaseChoice::Create {
                name: name.map(str::to_string),
            },
            service_id: None,
        }]
    };
    for (name, taken) in [
        (Some("reports"), None),
        (Some("orders-1"), Some("'postgres-orders-1'")),
        (Some("orders"), Some("'orders'")),
        (None, Some("'stack-app-postgres'")),
    ] {
        plan.databases = database(name);
        let checked = engine.check_database_names(&plan).await;
        let Some(taken) = taken else {
            checked.expect("the name is free");
            continue;
        };
        let problem = Problem::from(checked.expect_err("the name is taken"));
        assert_eq!(problem.status_code, 409, "{name:?}");
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains(taken), "{detail}");
        assert!(!detail.contains("used by service"), "{detail}");
    }

    // A name a restore is creating is no database yet that could be linked.
    // Neither the run nor the service it restores is named.
    let source = temps_entities::external_services::Entity::find()
        .filter(temps_entities::external_services::Column::Name.eq("orders"))
        .one(conn.as_ref())
        .await
        .expect("read the service")
        .expect("the service");
    temps_entities::users::ActiveModel {
        id: Set(1),
        name: Set("Operator".to_string()),
        email: Set("operator@example.test".to_string()),
        ..Default::default()
    }
    .insert(conn.as_ref())
    .await
    .expect("insert a user");
    temps_entities::restore_runs::ActiveModel {
        source_service_id: Set(source.id),
        target_service_name: Set(Some("archive".to_string())),
        mode: Set("new_service".to_string()),
        status: Set("running".to_string()),
        phase: Set("restore".to_string()),
        log_id: Set("log".to_string()),
        attempt: Set(1),
        created_by: Set(1),
        ..Default::default()
    }
    .insert(conn.as_ref())
    .await
    .expect("insert a restore run");
    plan.databases = database(Some("archive"));
    let being_restored = engine
        .check_database_names(&plan)
        .await
        .expect_err("the restore has the name");
    assert_eq!(
        being_restored.to_string(),
        "A restore is creating a managed database named 'archive'; wait for it to finish or \
         choose another name"
    );
    assert_eq!(Problem::from(being_restored).status_code, 409);

    // Two databases of the plan cannot have one name either, chosen for
    // both or chosen for one and the default of the other. Two types of
    // one kind are one database.
    for (first, second, refused) in [
        (
            ("postgres", Some("app-db")),
            ("redis", Some("app-db")),
            true,
        ),
        (("postgres", Some("stack-app-redis")), ("redis", None), true),
        (
            ("postgres", Some("app-db")),
            ("redis", Some("app-cache")),
            false,
        ),
        (
            ("s3", Some("app-files")),
            ("rustfs", Some("app-files")),
            false,
        ),
    ] {
        plan.databases = [first, second]
            .into_iter()
            .map(|(database_type, name)| PlannedDatabase {
                database_type: database_type.to_string(),
                choice: DatabaseChoice::Create {
                    name: name.map(str::to_string),
                },
                service_id: None,
            })
            .collect();
        let checked = engine.check_database_names(&plan).await;
        if !refused {
            checked.expect("every database has its own name");
            continue;
        }
        let problem = Problem::from(checked.expect_err("both have one name"));
        assert_eq!(problem.status_code, 400, "{first:?} {second:?}");
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("The postgres and the redis database"),
            "{detail}"
        );
    }
    plan.databases = database(None);

    // The same plan, stored meanwhile by a request with the same key, has
    // created the database: the caller gets that instantiation.
    let check = || {
        crate::instantiation_handlers::check_database_names_or_replay(
            &engine,
            1,
            "key-1",
            "stack-app",
            &plan,
        )
    };
    let refused = check().await.expect_err("nothing is stored yet");
    assert_eq!(refused.status_code, 409);
    let stored = engine
        .store(1, "key-1", "template", &plan, &PlanSecrets::default())
        .await
        .expect("store the plan");
    let replayed = check().await.expect("a repetition is no conflict");
    assert_eq!(replayed.map(|found| found.id), Some(stored.id));

    // Another project took the planned slug meanwhile, and the name of the
    // database under the next one is taken: no project is created.
    for (name, slug) in [("Shop", "shop"), ("Store", "store")] {
        temps_entities::project_groups::ActiveModel {
            name: Set(name.to_string()),
            slug: Set(slug.to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(conn.as_ref())
        .await
        .expect("insert a project");
    }
    temps_entities::external_services::ActiveModel {
        name: Set("store-2-postgres".to_string()),
        service_type: Set("postgres".to_string()),
        status: Set("running".to_string()),
        topology: Set("standalone".to_string()),
        ..Default::default()
    }
    .insert(conn.as_ref())
    .await
    .expect("insert a service");
    plan.target = PlannedTarget::NewProject {
        name: "Store".to_string(),
        slug: "store".to_string(),
    };
    plan.databases = database(None);
    engine
        .check_database_names(&plan)
        .await
        .expect("store-postgres is free");
    let operator = temps_entities::users::Entity::find_by_id(1)
        .one(conn.as_ref())
        .await
        .expect("read the user")
        .expect("the user");
    let refused = engine
        .step_project(
            &mut plan,
            &AuthContext::new_session(operator, temps_authz::Role::Admin),
            &RequestOrigin::default(),
        )
        .await
        .expect_err("store-2-postgres is taken");
    assert!(
        refused.to_string().contains("'store-2-postgres'"),
        "{refused}"
    );
    assert_eq!(plan.group_id, None);

    // In a project, the database is named after the project. One that
    // cannot be read does not make it the template's name.
    let group = temps_entities::project_groups::Entity::find()
        .filter(temps_entities::project_groups::Column::Slug.eq("shop"))
        .one(conn.as_ref())
        .await
        .expect("read the project")
        .expect("the project");
    for (group_id, status, says) in [
        (group.id, 409, "'shop-postgres'"),
        (group.id + 100, 404, "not found"),
    ] {
        plan.target = PlannedTarget::ExistingProject { group_id };
        plan.group_id = Some(group_id);
        plan.databases = database(None);
        let refused = engine
            .check_database_names(&plan)
            .await
            .expect_err("refused");
        let problem = Problem::from(refused);
        assert_eq!(problem.status_code, status);
        let detail = problem.body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains(says), "{detail}");
    }
}
