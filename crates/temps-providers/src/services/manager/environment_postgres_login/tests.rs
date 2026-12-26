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
    let recorded = RecordedPostgresLogin {
        id: project,
        environment_id: None,
    };
    let siblings = [recorded];
    assert_eq!(
        previous_login(owned_by(project).as_deref(), &siblings),
        Some(recorded)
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
            encrypted_service_model(
                4,
                serde_json::json!({
                    "username": "postgres",
                    "password": "administrator",
                    "database": "postgres",
                    "host": "localhost",
                    "port": "5432",
                }),
            )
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
        self.manager
            .settled_handovers(&(i32::MIN, i32::MIN, String::new()))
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
    let scoped = manager.scoped_postgres_login(10, 20).await.unwrap();
    assert_eq!(scoped.scope, PostgresLoginScope::Environment);
    assert_eq!(
        scoped.adoptable,
        serde_json::json!({"4": ["preview_project_production"]})
    );
    // The other environment is not affected.
    let other = manager.scoped_postgres_login(10, 21).await.unwrap();
    assert_eq!(
        (other.scope, other.switched_at),
        (PostgresLoginScope::Administrator, None)
    );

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

/// The administrator's login would open every database, so a server that is
/// too old is an error and not a reason to fall back to it.
#[tokio::test]
async fn an_older_server_never_gets_the_administrators_login_instead() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let manager = &fixture.manager;
    let refused = |error: ExternalServiceError| {
        assert!(
            matches!(
                error,
                ExternalServiceError::InvalidDatabaseProvisioning { service_id: 4, .. }
            ),
            "{error}"
        );
        assert!(error.to_string().contains("PostgreSQL 16"), "{error}");
    };
    fixture
        .sql("UPDATE external_services SET version = '15'")
        .await;
    let switch = manager.set_environment_postgres_login_enabled(10, 20, true);
    refused(switch.await.unwrap_err());
    let login = manager.environment_postgres_login(10, 20).await.unwrap();
    assert!(!login.enabled);
    let preview = manager
        .preview_environment_postgres_login(10, 20)
        .await
        .unwrap();
    assert_eq!(preview.databases.len(), 1);
    assert_eq!(preview.databases[0].outcome, LoginPreviewOutcome::Blocked);

    // Linked, or its version corrected, after the switch.
    fixture
        .sql("UPDATE external_services SET version = '18'")
        .await;
    manager
        .set_environment_postgres_login_enabled(10, 20, true)
        .await
        .unwrap();
    fixture
        .sql("UPDATE external_services SET version = '15'")
        .await;
    refused(manager.get_runtime_env_vars(4, 10, 20).await.unwrap_err());
    // What the deployment would get is not described as the administrator's
    // either. Environments without a login of their own keep that one.
    let variables = |environment_id| {
        let options = EnvironmentVariableOptions {
            include_docker: false,
            include_runtime: false,
            mask_sensitive: false,
            names_only: false,
        };
        manager.get_environment_variables(4, Some(10), Some(environment_id), options)
    };
    refused(variables(20).await.unwrap_err());
    let other = variables(21).await.unwrap().variables;
    assert_eq!(other["POSTGRES_USER"], "postgres");
}

#[tokio::test]
async fn a_variable_preview_names_the_login_the_deployment_gets() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let manager = &fixture.manager;
    manager
        .set_environment_postgres_login_enabled(10, 20, true)
        .await
        .unwrap();
    let options = EnvironmentVariableOptions {
        include_docker: false,
        include_runtime: false,
        mask_sensitive: false,
        names_only: false,
    };
    let user = |environment_id| {
        let options = options.clone();
        async move {
            let variables = manager
                .get_environment_variables(4, Some(10), Some(environment_id), options)
                .await
                .unwrap()
                .variables;
            assert!(
                environment_id != 20 || variables["POSTGRES_PASSWORD"] == "***",
                "{variables:?}"
            );
            variables["POSTGRES_USER"].clone()
        }
    };
    assert_eq!(user(20).await, "environment_login_pending");
    let login = manager
        .allocate_environment_postgres_login(10, 20, 4)
        .await
        .unwrap();
    assert_eq!(user(20).await, ProjectLoginAccess::role_name(login.id));
    let other = user(21).await;
    assert!(
        !other.starts_with("environment_login") && other != ProjectLoginAccess::role_name(login.id),
        "{other}"
    );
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
    let recorded = manager.postgres_logins_of_project(10, 4).await.unwrap();
    for (id, environment_id) in [(first.id, 20), (other.id, 21)] {
        assert!(recorded.contains(&RecordedPostgresLogin {
            id,
            environment_id: Some(environment_id),
        }));
    }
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
    // It is hidden before it is stopped, which may fail.
    fixture
        .sql(
            "UPDATE deployment_containers SET deleted_at = now(), status = 'removing' WHERE id = 1",
        )
        .await;
    assert_eq!(fixture.settled().await, 0);
    // A drained node stops it later, and one that is lost never says so.
    for status in ["retired", "failed_over", "failed_over_recovering"] {
        for (hidden, settled) in [("5 minutes", 0), ("2 days", 1)] {
            fixture
                .sql(&format!(
                    "UPDATE deployment_containers SET status = '{status}',
                        deleted_at = now() - interval '{hidden}' WHERE id = 1"
                ))
                .await;
            assert_eq!(fixture.settled().await, settled, "{status} {hidden}");
        }
    }
    fixture
        .sql("UPDATE deployment_containers SET deleted_at = now(), status = 'removed' WHERE id = 1")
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

/// A link changed to one shared database sends another environment's
/// deployment to a database that an environment has for itself.
#[tokio::test]
async fn a_deployment_never_takes_the_database_of_another_live_environment() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let manager = &fixture.manager;
    let held_by = |environment_id| RecordedPostgresLogin {
        id: Uuid::from_u128(1),
        environment_id,
    };
    let check = |previous, environment_id| {
        manager.check_previous_login(previous, 4, "shop", (10, environment_id))
    };
    let error = check(held_by(Some(20)), 21).await.unwrap_err();
    assert!(
        matches!(
            error,
            ExternalServiceError::InvalidDatabaseProvisioning { service_id: 4, .. }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("'production'"), "{error}");
    // Its own login, or the project's, is what a switch is for.
    check(held_by(Some(20)), 20).await.unwrap();
    check(held_by(None), 21).await.unwrap();
    // Nothing runs for a deleted environment.
    fixture
        .sql("UPDATE environments SET deleted_at = now() WHERE id = 20")
        .await;
    check(held_by(Some(20)), 21).await.unwrap();
    fixture.sql("DELETE FROM environments WHERE id = 20").await;
    check(held_by(Some(20)), 21).await.unwrap();
}

/// The first deployment read the previous credential and is still building
/// when a second one, after the switch, moves the database.
#[tokio::test]
async fn a_switch_waits_for_a_first_deployment_on_its_way() {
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
                (100, 10, 20, 'first', 'pending', '{}', now() - interval '1 hour', now()),
                (101, 10, 20, 'second', 'running', '{}', now(), now()),
                (102, 10, 21, 'other', 'running', '{}', now() - interval '1 hour', now());",
        )
        .await;
    for (state, settled) in [
        ("pending", 0),
        ("running", 0),
        ("deploying", 0),
        ("built", 0),
        ("ready", 0),
        ("failed", 1),
        ("cancelled", 1),
    ] {
        fixture
            .sql(&format!(
                "UPDATE deployments SET state = '{state}' WHERE id = 100"
            ))
            .await;
        assert_eq!(fixture.settled().await, settled, "{state}");
    }
    // A crash can leave one behind that nothing ever finishes.
    fixture
        .sql(
            "UPDATE deployments SET state = 'pending', created_at = now() - interval '2 days'
             WHERE id = 100",
        )
        .await;
    assert_eq!(fixture.settled().await, 1);
}

/// The way back from the environment's login failed after it was recorded, and
/// the environment uses another database since.
#[test]
fn a_move_that_failed_ends_the_access_of_the_login_that_does_not_own_the_database() {
    let (project, own) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let handover = |current_login| handovers::Model {
        service_id: 4,
        environment_id: 20,
        database_name: "shop".into(),
        previous_login: own,
        current_login,
        switched_at: Utc::now(),
        recorded_at: Utc::now(),
    };
    let back = handover(Some(project));
    let role = ProjectLoginAccess::role_name;
    assert_eq!(
        settling_logins(&back, Some(&role(own))),
        Some((project, own))
    );
    for owner in [Some(role(project)), Some("postgres".into()), None] {
        assert_eq!(
            settling_logins(&back, owner.as_deref()),
            Some((own, project)),
            "{owner:?}"
        );
    }
    assert_eq!(settling_logins(&handover(None), Some(&role(own))), None);
}

/// Environment 21 was deployed while the project shared one database, which
/// is now environment 20's own: 21's container still uses it.
#[tokio::test]
async fn a_switch_waits_for_containers_deployed_before_the_link_changed() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql(
            "INSERT INTO environment_postgres_logins
                (id, project_id, environment_id, service_id, password_encrypted)
             VALUES ('00000000-0000-0000-0000-000000000002', 10, 20, 4, 'encrypted-test-value');
             INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             VALUES (4, 20, 'shop', '00000000-0000-0000-0000-000000000001',
                '00000000-0000-0000-0000-000000000002', now());
             INSERT INTO deployments
                (id, project_id, environment_id, slug, state, metadata, created_at, updated_at)
             VALUES (100, 10, 21, 'other', 'completed', '{}', now() - interval '1 hour', now());
             INSERT INTO deployment_containers
                (id, deployment_id, container_id, container_name, health_state, created_at, deployed_at)
             VALUES (1, 100, 'other', 'other', 'healthy', now(), now());
             UPDATE project_services SET updated_at = now() - interval '1 minute';",
        )
        .await;
    assert_eq!(fixture.settled().await, 0);
    // Removing the link stops no container.
    fixture.sql("DELETE FROM project_services").await;
    assert_eq!(fixture.settled().await, 0);
    // One deployed after the database moved never used it.
    fixture
        .sql("UPDATE postgres_login_handovers SET recorded_at = now() - interval '2 hours'")
        .await;
    assert_eq!(fixture.settled().await, 1);
    fixture
        .sql(
            "UPDATE postgres_login_handovers SET recorded_at = now();
             INSERT INTO project_services
                (project_id, service_id, database_provisioning_mode, created_at, updated_at)
             VALUES (10, 4, 'project_environment', now(), now() - interval '1 minute');",
        )
        .await;
    assert_eq!(fixture.settled().await, 0);
    // Deployed after the link changed, it has a database of its own.
    fixture
        .sql("UPDATE deployments SET created_at = now() WHERE id = 100")
        .await;
    assert_eq!(fixture.settled().await, 1);
    fixture
        .sql(
            "UPDATE deployments SET created_at = now() - interval '1 hour' WHERE id = 100;
             UPDATE deployment_containers SET deleted_at = now() WHERE id = 1;",
        )
        .await;
    assert_eq!(fixture.settled().await, 1);
}

#[tokio::test]
async fn one_pass_goes_through_every_switch_whatever_fails() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    // More than are read at once, on a server this control plane cannot
    // reach.
    fixture
        .sql(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             SELECT 4, 100 + n, 'shop', '00000000-0000-0000-0000-000000000001',
                '00000000-0000-0000-0000-000000000002', now()
             FROM generate_series(1, 120) n",
        )
        .await;
    let (settled, failures) = fixture.manager.settle_postgres_logins().await.unwrap();
    assert_eq!((settled, failures.len()), (0, 120));
}

/// The link changed while a switch was pending, so the environment has handed
/// over two databases. Both end, and the login they share is left only with
/// the last one.
#[tokio::test]
async fn every_database_of_a_switch_is_settled_on_its_own() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             SELECT 4, 20, name, '00000000-0000-0000-0000-000000000001',
                '00000000-0000-0000-0000-000000000002', now()
             FROM unnest(ARRAY['shop', 'shop_two']) name",
        )
        .await;
    assert_eq!(fixture.settled().await, 2);
    let manager = &fixture.manager;
    let login = manager.environment_postgres_login(10, 20).await.unwrap();
    assert_eq!(login.handing_over, [4]);
    let share = || {
        let (from, to) = (Uuid::from_u128(1), Uuid::from_u128(2));
        manager.logins_share_another_database(4, "shop", from, to)
    };
    assert!(share().await.unwrap());
    fixture
        .sql("DELETE FROM postgres_login_handovers WHERE database_name = 'shop_two'")
        .await;
    assert!(!share().await.unwrap());
}

/// Back to the administrator's login: only an environment that had a login of
/// its own has something to give back, and one that uses it again keeps it.
#[tokio::test]
async fn a_login_given_up_for_the_administrators_is_taken_back() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let manager = &fixture.manager;
    let service = manager.get_service(4).await.unwrap();
    let parameters = manager.parameters_of(&service).unwrap();
    let hand_over = |login, switched_at| {
        manager.hand_over_postgres_database(
            &service,
            &parameters,
            "shop",
            (10, 20),
            login,
            switched_at,
        )
    };
    let own = manager
        .allocate_environment_postgres_login(10, 20, 4)
        .await
        .unwrap();
    hand_over(None, None).await.unwrap();
    // This control plane has no Docker, so asking who owns the database fails
    // and the deployment stops instead of forgetting the login.
    hand_over(None, Some(Utc::now())).await.unwrap_err();

    fixture
        .sql(&format!(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             VALUES (4, 20, 'shop', '{0}', NULL, now()), (4, 20, 'other', '{0}', NULL, now()),
                (4, 21, 'shop', '{0}', NULL, now())",
            own.id
        ))
        .await;
    hand_over(Some(own.id), Some(Utc::now())).await.unwrap();
    let left: Vec<_> = handovers::Entity::find()
        .all(fixture.db.as_ref())
        .await
        .unwrap()
        .into_iter()
        .map(|handover| (handover.environment_id, handover.database_name))
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(!left.contains(&(20, "shop".to_string())), "{left:?}");
}

/// The database first went from the project's login to the environment's own.
/// Leaving that again failed, or was undone, before anything settled: the
/// project's login may still be in the environment's.
#[tokio::test]
async fn a_login_that_is_kept_after_all_ends_the_access_of_the_one_before() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let (project, own) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let siblings = [RecordedPostgresLogin {
        id: project,
        environment_id: None,
    }];
    let switched_at = Utc::now();
    // Back to the project's login, and back to the administrator's.
    for given_up_for in [format!("'{project}'"), "NULL".into()] {
        fixture
            .sql(&format!(
                "INSERT INTO postgres_login_handovers
                    (service_id, environment_id, database_name, previous_login, current_login, switched_at)
                 VALUES (4, 20, 'shop', '{own}', {given_up_for}, now() - interval '1 hour'),
                    (4, 21, 'shop', '{own}', {given_up_for}, now() - interval '1 hour')"
            ))
            .await;
        // The second deployment finds nothing more to change.
        for _ in 0..2 {
            fixture
                .manager
                .keep_postgres_login(
                    (4, 20, "shop".into()),
                    own,
                    &siblings,
                    &[],
                    Some(switched_at),
                )
                .await
                .unwrap();
        }
        let rows = handovers::Entity::find()
            .all(fixture.db.as_ref())
            .await
            .unwrap();
        let logins = |environment_id| {
            let row = rows
                .iter()
                .find(|row| row.environment_id == environment_id)
                .unwrap();
            (row.previous_login, row.current_login)
        };
        assert_eq!(logins(20), (project, Some(own)));
        assert_eq!(logins(21).0, own);
        fixture.sql("DELETE FROM postgres_login_handovers").await;
    }
}

/// A backup made during a switch brings the previous login's access back, after
/// Temps ended it and forgot the switch.
#[tokio::test]
async fn access_that_a_restored_backup_brings_back_is_ended_again() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let (project, own) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let siblings = [RecordedPostgresLogin {
        id: project,
        environment_id: None,
    }];
    let deploy = |still_in: Vec<String>| {
        let siblings = &siblings;
        let manager = &fixture.manager;
        async move {
            manager
                .keep_postgres_login((4, 20, "shop".into()), own, siblings, &still_in, None)
                .await
                .unwrap()
        }
    };
    let recorded = || async {
        handovers::Entity::find()
            .filter(handovers::Column::DatabaseName.eq("shop"))
            .all(fixture.db.as_ref())
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.previous_login, row.current_login))
            .collect::<Vec<_>>()
    };
    // Nobody but a login of this project is touched.
    deploy(vec![]).await;
    deploy(vec![ProjectLoginAccess::role_name(Uuid::from_u128(9))]).await;
    assert!(recorded().await.is_empty());
    // Another database still being handed over explains it.
    fixture
        .sql(&format!(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             VALUES (4, 20, 'other', '{project}', '{own}', now())"
        ))
        .await;
    let member = vec![ProjectLoginAccess::role_name(project)];
    deploy(member.clone()).await;
    assert!(recorded().await.is_empty());
    fixture.sql("DELETE FROM postgres_login_handovers").await;
    for _ in 0..2 {
        deploy(member.clone()).await;
        assert_eq!(recorded().await, [(project, Some(own))]);
    }
    assert_eq!(fixture.settled().await, 1);

    // The other way round, the project's login finds that of environment 20.
    // Another environment's deployment leaves it alone while 20 exists.
    let of_environment = [RecordedPostgresLogin {
        id: own,
        environment_id: Some(20),
    }];
    let still_in = [ProjectLoginAccess::role_name(own)];
    for (deployed, deleted, expected) in [(21, false, 0), (20, false, 1), (21, true, 1)] {
        fixture.sql("DELETE FROM postgres_login_handovers").await;
        if deleted {
            fixture
                .sql("UPDATE environments SET deleted_at = now() WHERE id = 20")
                .await;
        }
        fixture
            .manager
            .keep_postgres_login(
                (4, deployed, "shop".into()),
                project,
                &of_environment,
                &still_in,
                None,
            )
            .await
            .unwrap();
        assert_eq!(recorded().await.len(), expected, "{deployed} {deleted}");
    }
}

/// PostgreSQL has one login in the other, for the whole server. Undoing the
/// switch of one database is fine; two databases going opposite ways are not.
#[tokio::test]
async fn a_switch_waits_for_one_going_the_opposite_way() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let (project, own) = (Uuid::from_u128(1), Uuid::from_u128(2));
    fixture
        .sql(&format!(
            "INSERT INTO postgres_login_handovers
                (service_id, environment_id, database_name, previous_login, current_login, switched_at)
             VALUES (4, 20, 'shop', '{own}', '{project}', now())"
        ))
        .await;
    let check = |database, previous, login| {
        fixture
            .manager
            .check_opposite_switch(4, 10, database, previous, login)
    };
    check("shop", project, own).await.unwrap();
    check("shop_two", own, project).await.unwrap();
    let error = check("shop_two", project, own).await.unwrap_err();
    assert!(
        matches!(
            error,
            ExternalServiceError::InvalidDatabaseProvisioning { service_id: 4, .. }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("'shop'"), "{error}");
}
