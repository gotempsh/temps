// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::services::test_support::{
    control_plane_manager_with_db, encrypted_service_model, environment_model,
    environment_preview_project,
};
use sea_orm::{ConnectionTrait, DatabaseConnection, IntoActiveModel};
use temps_entities::projects;

fn link(project_id: i32, environment: Option<i32>, database: &str) -> LinkedDatabase {
    LinkedDatabase {
        project_id,
        project_name: "shop".into(),
        project_slug: "shop".into(),
        environment: environment.map(|id| LinkedEnvironment {
            id,
            name: "production".into(),
            slug: "production".into(),
        }),
        mode: match environment {
            Some(_) => DatabaseProvisioningMode::ProjectEnvironment,
            None => DatabaseProvisioningMode::Project,
        },
        database: database.into(),
        scope: database.into(),
    }
}

#[test]
fn an_environment_takes_only_its_own_databases() {
    let links = [
        (4, link(10, Some(20), "shop_production")),
        (4, link(10, Some(21), "shop_preview")),
        (4, link(11, Some(30), "other_production")),
        (5, link(10, Some(20), "shop_production")),
    ];
    let own = environment_databases(&links, 10, 20).unwrap();
    assert_eq!(
        serde_json::to_value(own).unwrap(),
        serde_json::json!({"4": ["shop_production"], "5": ["shop_production"]})
    );
}

#[test]
fn a_shared_database_refuses_a_login_of_its_own() {
    for (other, expected) in [
        (link(10, None, "shop"), "every environment of the project"),
        (
            link(10, Some(21), "shop_production"),
            "another environment of the project",
        ),
        (link(11, Some(30), "shop_production"), "another project"),
        (link(11, None, "shop_production"), "another project"),
    ] {
        let links = [(4, link(10, Some(20), "shop_production")), (4, other)];
        let error = environment_databases(&links, 10, 20).unwrap_err();
        assert!(
            matches!(
                error,
                ExternalServiceError::InvalidDatabaseProvisioning { service_id: 4, .. }
            ),
            "{error}"
        );
        assert!(error.to_string().contains(expected), "{error}");
    }
    // The same name on another server is another database.
    let links = [
        (4, link(10, Some(20), "shop_production")),
        (5, link(11, Some(30), "shop_production")),
    ];
    assert!(environment_databases(&links, 10, 20).is_ok());
}

#[test]
fn only_a_login_recorded_for_the_project_hands_its_database_over() {
    let (project, neighbour) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let owned_by = |login| Some(ProjectLoginAccess::role_name(login));
    let siblings = [project];
    assert_eq!(
        previous_login(owned_by(project).as_deref(), &siblings),
        Some(project)
    );
    assert_eq!(
        previous_login(owned_by(neighbour).as_deref(), &siblings),
        None
    );
    assert_eq!(previous_login(Some("postgres"), &siblings), None);
    assert_eq!(previous_login(None, &siblings), None);
}

/// Project 10 with environments 20 and 21, linked to PostgreSQL service 4
/// with a database per environment, in a migrated database.
struct Fixture {
    _database: temps_test_utils::TestDatabase,
    db: Arc<DatabaseConnection>,
    manager: Arc<ExternalServiceManager>,
}

impl Fixture {
    async fn new() -> Option<Self> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping environment login test: no database available");
            return None;
        }
        let database = temps_test_utils::TestDatabase::with_migrations()
            .await
            .unwrap();
        let db = database.connection_arc();
        projects::Entity::insert(environment_preview_project(10).into_active_model())
            .exec(db.as_ref())
            .await
            .unwrap();
        for (id, slug) in [(20, "production"), (21, "preview")] {
            environments::Entity::insert(environment_model(id, 10, slug).into_active_model())
                .exec(db.as_ref())
                .await
                .unwrap();
        }
        external_services::Entity::insert(
            encrypted_service_model(4, serde_json::json!({"username": "postgres"}))
                .into_active_model(),
        )
        .exec(db.as_ref())
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO project_services
                (project_id, service_id, database_provisioning_mode, created_at, updated_at)
             VALUES (10, 4, 'project_environment', now(), now())",
        )
        .await
        .unwrap();
        let manager = Arc::new(control_plane_manager_with_db(db.clone()));
        Some(Self {
            _database: database,
            db,
            manager,
        })
    }

    async fn sql(&self, statement: &str) {
        self.db.execute_unprepared(statement).await.unwrap();
    }

    async fn settled(&self) -> usize {
        handovers::Model::find_by_statement(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            SETTLED_HANDOVERS,
            [50_i64.into()],
        ))
        .all(self.db.as_ref())
        .await
        .unwrap()
        .len()
    }
}

#[tokio::test]
async fn an_environment_follows_its_project_until_it_opts_in_and_after_it_opts_out() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let manager = &fixture.manager;
    // What an upgraded installation has: a project that never chose.
    fixture
        .sql("DELETE FROM project_postgres_login_settings")
        .await;
    let login = manager.environment_postgres_login(10, 20).await.unwrap();
    assert_eq!(
        (login.enabled, login.scope),
        (false, PostgresLoginScope::Administrator)
    );

    assert!(!manager
        .set_environment_postgres_login_enabled(10, 20, true)
        .await
        .unwrap());
    let scoped = manager
        .scoped_postgres_login(10, 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scoped.scope, PostgresLoginScope::Environment);
    assert_eq!(
        scoped.adoptable,
        serde_json::json!({"4": ["preview_project_production"]})
    );
    // The other environment is not affected.
    assert_eq!(manager.scoped_postgres_login(10, 21).await.unwrap(), None);

    assert!(manager
        .set_environment_postgres_login_enabled(10, 20, false)
        .await
        .unwrap());
    fixture
        .sql("INSERT INTO project_postgres_login_settings (project_id, enabled) VALUES (10, true)")
        .await;
    let login = manager.environment_postgres_login(10, 20).await.unwrap();
    assert_eq!(
        (login.enabled, login.scope),
        (false, PostgresLoginScope::Project)
    );
}

#[tokio::test]
async fn an_environment_of_another_project_cannot_be_switched() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let error = fixture
        .manager
        .set_environment_postgres_login_enabled(11, 20, true)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ExternalServiceError::EnvironmentNotFound {
                environment_id: 20,
                project_id: 11
            }
        ),
        "{error}"
    );
    let rows = login_settings::Entity::find()
        .all(fixture.db.as_ref())
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn each_environment_gets_one_stable_login_of_its_own() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let manager = &fixture.manager;
    let (first, again) = tokio::join!(
        manager.allocate_environment_postgres_login(10, 20, 4),
        manager.allocate_environment_postgres_login(10, 20, 4),
    );
    let (first, again) = (first.unwrap(), again.unwrap());
    assert_eq!(first.id, again.id);
    assert_eq!(first.password, again.password);
    let other = manager
        .allocate_environment_postgres_login(10, 21, 4)
        .await
        .unwrap();
    assert_ne!(first.id, other.id);
    assert_ne!(first.password, other.password);
    let stored = logins::Entity::find()
        .all(fixture.db.as_ref())
        .await
        .unwrap();
    assert!(stored
        .iter()
        .all(|login| login.password_encrypted != first.password));

    // It is still the project's after the environment is gone, and never
    // another project's.
    fixture.sql("DELETE FROM environments WHERE id = 20").await;
    let ids = manager.postgres_logins_of_project(10, 4).await.unwrap();
    assert!(ids.contains(&first.id) && ids.contains(&other.id));
    assert!(manager
        .postgres_logins_of_project(11, 4)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_switch_settles_only_when_no_older_container_is_left() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             VALUES (4, 20, 'shop', '00000000-0000-0000-0000-000000000001',
                '00000000-0000-0000-0000-000000000002', now() - interval '10 minutes');
             INSERT INTO deployments
                (id, project_id, environment_id, slug, state, metadata, created_at, updated_at)
             VALUES
                (100, 10, 20, 'old', 'completed', '{}', now() - interval '1 hour', now()),
                (101, 10, 20, 'new', 'running', '{}', now() - interval '5 minutes', now());
             INSERT INTO deployment_containers
                (id, deployment_id, container_id, container_name, health_state, created_at, deployed_at)
             VALUES
                (1, 100, 'old', 'old', 'healthy', now(), now()),
                (2, 101, 'new', 'new', 'healthy', now(), now());
             UPDATE environments SET current_deployment_id = 100 WHERE id = 20;",
        )
        .await;
    // The new version is starting beside the old one.
    assert_eq!(fixture.settled().await, 0);
    // It serves, but the old container is still draining.
    fixture
        .sql("UPDATE environments SET current_deployment_id = 101 WHERE id = 20")
        .await;
    assert_eq!(fixture.settled().await, 0);
    fixture
        .sql("UPDATE deployment_containers SET deleted_at = now() WHERE id = 1")
        .await;
    assert_eq!(fixture.settled().await, 1);
    // An older deployment is current without containers, as while paused.
    fixture
        .sql("UPDATE environments SET current_deployment_id = 100 WHERE id = 20")
        .await;
    assert_eq!(fixture.settled().await, 0);
    // A deleted environment holds nothing back.
    fixture
        .sql("UPDATE environments SET deleted_at = now() WHERE id = 20")
        .await;
    assert_eq!(fixture.settled().await, 1);
    fixture.sql("DELETE FROM environments WHERE id = 20").await;
    assert_eq!(fixture.settled().await, 1);
}

#[tokio::test]
async fn a_switch_that_cannot_be_settled_is_kept_and_reported() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             VALUES (4, 20, 'shop', '00000000-0000-0000-0000-000000000001',
                '00000000-0000-0000-0000-000000000002', now());",
        )
        .await;
    // This control plane has no Docker, so it cannot reach the server.
    let (settled, failures) = fixture.manager.settle_postgres_logins().await.unwrap();
    assert_eq!((settled, failures.len()), (0, 1));
    assert_eq!(failures[0].handover.environment_id, 20);
    let login = fixture
        .manager
        .environment_postgres_login(10, 20)
        .await
        .unwrap();
    assert_eq!(login.handing_over, [4]);
}
