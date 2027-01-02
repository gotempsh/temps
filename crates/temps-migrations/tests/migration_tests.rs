// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "integration test: reads fixture configuration from the environment"
)]
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, TransactionTrait};
use sea_orm_migration::{MigrationTrait, MigratorTrait, SchemaManager};
use temps_test_containers::TestContainerExt;
use testcontainers::{
    core::{ContainerPort, WaitFor},
    runners::AsyncRunner,
    GenericImage, ImageExt,
};

use temps_migrations::{Migrator, ReconcileOtelTraceSummariesMigration};

/// Wait until the *real* PostgreSQL server is accepting connections.
///
/// Without this, `start()` returns as soon as the container is running, which
/// is long before PostgreSQL can serve clients — the tests then raced the
/// database and failed intermittently in CI with
/// `error communicating with database: Connection reset by peer (os error 104)`
/// and `FATAL: the database system is starting up`.
///
/// The stream matters. The `timescaledb-ha` entrypoint boots a *temporary*
/// server to run initdb, shuts it down, then starts the real one, and each
/// logs "database system is ready to accept connections" once. Verified
/// against `timescale/timescaledb-ha:pg18`, the temporary server logs to
/// **stdout** (`[40] LOG: …`) and the real server to **stderr** (`[1] LOG: …`).
/// Matching on stderr therefore targets the real server directly — do not
/// "fix" this by matching stdout or by waiting for two occurrences, because
/// each stream only ever carries one.
fn postgres_ready_wait_for() -> WaitFor {
    WaitFor::message_on_stderr("database system is ready to accept connections")
}

/// testcontainers' default startup timeout is 60s. This repository's
/// convention is to run many Docker-backed integration tests concurrently, so
/// a container can legitimately take longer than that to become ready under
/// contention. Matches the budget used by `temps_test_utils`.
const CONTAINER_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The migration whose reversibility `test_api_traffic_ai_and_model_catalog_migrations`
/// exercises.
const MIGRATION_EXTERNAL_SERVICE_CREATOR: &str = "m20260830_000001_add_external_service_creator";

/// How many migrations are registered from `name` onwards, inclusive: the
/// `Migrator::down` steps that reach it on a fully migrated database, and
/// what to subtract from the registered count to stop just before it.
///
/// A reversibility test that hardcodes `Some(1)` is only correct until the next
/// migration is appended, and then it fails by rolling back something unrelated
/// — which looks like the migration under test is broken. Deriving the count
/// from the registered list keeps the assertion about the migration it names.
/// To roll back, use [`roll_back_through`], which also fits a database
/// migrated only part-way.
fn steps_back_to(name: &str) -> u32 {
    let migrations = Migrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == name)
        .unwrap_or_else(|| {
            panic!(
                "migration `{name}` is not registered in `Migrator`; update this test's constant \
                 if it was renamed"
            )
        });
    (migrations.len() - position) as u32
}

/// Roll `db` back to just before migration `name`: undo it and every
/// migration applied after it, counting what `db` has actually applied. A
/// test that migrated only up to `name` rolls back exactly that far, however
/// many migrations are registered after it; [`steps_back_to`] counts from
/// the newest registered one, so it fits only a fully migrated database.
async fn roll_back_through(db: &DatabaseConnection, name: &str) -> Result<(), sea_orm::DbErr> {
    let position = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == name)
        .unwrap_or_else(|| {
            panic!(
                "migration `{name}` is not registered in `Migrator`; update this test's constant \
                 if it was renamed"
            )
        });
    let applied = Migrator::get_applied_migrations(db).await?.len();
    assert!(
        applied > position,
        "migration `{name}` is not applied ({applied} migrations are), so there is nothing to \
         roll back through"
    );
    Migrator::down(db, Some((applied - position) as u32)).await
}

#[tokio::test]
async fn test_bunny_delivery_downgrade_preserves_active_profiles() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping Bunny migration downgrade test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    db.execute_unprepared(
        "INSERT INTO delivery_profiles (name, provider_kind, bunny_pull_zone_id, bunny_hostname, bunny_api_key_encrypted) \
         VALUES ('Bunny profile', 'bunny', 42, 'example.b-cdn.net', 'encrypted')",
    )
    .await?;

    let error = roll_back_through(&db, "m20260929_000001_add_bunny_delivery")
        .await
        .expect_err("downgrade must refuse to discard an active Bunny profile");
    assert!(error
        .to_string()
        .contains("remove their bindings and profiles first"));
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM delivery_profiles WHERE provider_kind = 'bunny'"
                .to_string(),
        ))
        .await?
        .expect("profile count row");
    assert_eq!(row.try_get::<i32>("", "count")?, 1);
    Ok(())
}

async fn env_var_preview_default(db: &DatabaseConnection) -> anyhow::Result<String> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_default \
             FROM information_schema.columns \
             WHERE table_schema = 'public' \
               AND table_name = 'env_vars' \
               AND column_name = 'include_in_preview'"
                .to_string(),
        ))
        .await?
        .expect("env_vars.include_in_preview metadata exists");
    Ok(row.try_get("", "column_default")?)
}

async fn env_var_preview_value(db: &DatabaseConnection, id: i32) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT include_in_preview FROM env_vars WHERE id = $1",
            [id.into()],
        ))
        .await?
        .expect("migration fixture env var exists");
    Ok(row.try_get("", "include_in_preview")?)
}

async fn project_secret_preview_value(db: &DatabaseConnection, id: i32) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT include_in_preview FROM secrets WHERE id = $1",
            [id.into()],
        ))
        .await?
        .expect("migration fixture project secret exists");
    Ok(row.try_get("", "include_in_preview")?)
}

async fn project_secret_preview_default(db: &DatabaseConnection) -> anyhow::Result<String> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_default \
             FROM information_schema.columns \
             WHERE table_schema = 'public' \
               AND table_name = 'secrets' \
               AND column_name = 'include_in_preview'"
                .to_string(),
        ))
        .await?
        .expect("secrets.include_in_preview metadata exists");
    Ok(row.try_get("", "column_default")?)
}

async fn managed_monitor_schema_state(db: &DatabaseConnection) -> anyhow::Result<(bool, bool)> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT \
                EXISTS (SELECT 1 FROM information_schema.columns \
                  WHERE table_schema = 'public' \
                    AND table_name = 'status_monitors' \
                    AND column_name = 'is_managed') AS has_column, \
                to_regclass('idx_status_monitors_managed_environment') IS NOT NULL AS has_index"
                .to_string(),
        ))
        .await?
        .expect("schema-state query returns one row");
    Ok((
        row.try_get("", "has_column")?,
        row.try_get("", "has_index")?,
    ))
}

async fn service_project_identity_schema_state(
    db: &DatabaseConnection,
) -> anyhow::Result<(bool, bool)> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT \
                EXISTS (SELECT 1 FROM information_schema.columns \
                  WHERE table_schema = 'public' \
                    AND table_name = 'projects' \
                    AND column_name = 'project_type') AS has_project_type, \
                EXISTS (SELECT 1 FROM information_schema.columns \
                  WHERE table_schema = 'public' \
                    AND table_name = 'projects' \
                    AND column_name = 'service_template') AS has_service_template"
                .to_string(),
        ))
        .await?
        .expect("schema-state query returns one row");
    Ok((
        row.try_get("", "has_project_type")?,
        row.try_get("", "has_service_template")?,
    ))
}

#[tokio::test]
async fn test_service_project_identity_migration_defaults_down_and_reup() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping service-project identity migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping service-project identity migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260903_000001_add_service_project_identity";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert_eq!(
        service_project_identity_schema_state(&db).await?,
        (false, false)
    );

    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug, template_slug) \
         VALUES \
         ('Keycloak', '', '', '.', 'main', 'dockerfile', now(), now(), 'keycloak-test', 'keycloak'), \
         ('Static', '', '', '.', 'main', 'static', now(), now(), 'static-test', NULL), \
         ('Vite', '', '', '.', 'main', 'vite', now(), now(), 'vite-test', NULL), \
         ('Nixpacks static', '', '', '.', 'main', 'nixpacks', now(), now(), 'nixpacks-static-test', NULL), \
         ('Server', '', '', '.', 'main', 'nodejs', now(), now(), 'server-test', NULL)",
    )
    .await?;
    db.execute_unprepared(
        "UPDATE projects SET preset_config = '{\"preset\":\"nixpacks\",\"providers\":[\"static\"]}'::jsonb \
         WHERE slug = 'nixpacks-static-test'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        service_project_identity_schema_state(&db).await?,
        (true, true)
    );
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT slug, project_type FROM projects \
            WHERE slug IN ('keycloak-test', 'nixpacks-static-test', 'static-test', 'server-test', 'vite-test') ORDER BY slug"
                .to_string(),
        ))
        .await?;
    let project_types = rows
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "slug")?,
                row.try_get::<String>("", "project_type")?,
            ))
        })
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()?;
    assert_eq!(
        project_types,
        vec![
            ("keycloak-test".to_string(), "server".to_string()),
            ("nixpacks-static-test".to_string(), "static".to_string()),
            ("server-test".to_string(), "server".to_string()),
            ("static-test".to_string(), "static".to_string()),
            ("vite-test".to_string(), "static".to_string()),
        ]
    );

    let service_without_release = db
        .execute_unprepared(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug, project_type) \
             VALUES ('Invalid service', '', '', '.', 'main', 'dockerfile', now(), now(), \
                     'invalid-service', 'service')",
        )
        .await;
    assert!(
        service_without_release.is_err(),
        "a service project must persist its exact template release"
    );

    for (slug_column, case) in [("NULL", "null"), ("'   '", "blank")] {
        let statement = format!(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug, project_type, service_template, template_slug) \
             VALUES ('Invalid service identity', '', '', '.', 'main', 'dockerfile', now(), now(), \
                     'invalid-service-{case}', 'service', '{{}}'::jsonb, {slug_column})"
        );
        assert!(
            db.execute_unprepared(&statement).await.is_err(),
            "a service project with a {case} template slug must be rejected"
        );
    }

    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug, project_type, service_template, template_slug) \
         VALUES ('Valid service', '', '', '.', 'main', 'dockerfile', now(), now(), \
                 'valid-service', 'service', '{}'::jsonb, 'keycloak')",
    )
    .await?;

    let server_with_release = db
        .execute_unprepared(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug, project_type, service_template) \
             VALUES ('Invalid server', '', '', '.', 'main', 'nodejs', now(), now(), \
                     'invalid-server', 'server', '{}'::jsonb)",
        )
        .await;
    assert!(
        server_with_release.is_err(),
        "a regular project cannot carry service-template identity"
    );

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(
        service_project_identity_schema_state(&db).await?,
        (false, false)
    );
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        service_project_identity_schema_state(&db).await?,
        (true, true)
    );
    Ok(())
}

#[tokio::test]
async fn test_source_built_service_release_migration_relaxes_identity_constraint(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping source-built service release migration test: external database configured"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping source-built service release migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261013_000003_allow_source_built_service_release";
    let migrations = Migrator::migrations();
    assert!(
        migrations
            .iter()
            .any(|migration| migration.name() == target),
        "migration {target} not found in Migrator"
    );
    Migrator::up(&db, None).await?;

    let insert = |slug: &str, project_type: &str, release: &str, template_slug: &str| {
        format!(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, \
              slug, project_type, service_template, template_slug) \
             VALUES ('{slug}', '', '', '.', 'main', 'dockerfile', now(), now(), \
                     '{slug}', '{project_type}', {release}, {template_slug})"
        )
    };

    // A source-built service of an app keeps its lifecycle and its release,
    // with the template it came from.
    for (slug, project_type) in [("built-server", "server"), ("built-static", "static")] {
        db.execute_unprepared(&insert(slug, project_type, "'{}'::jsonb", "'infra-app'"))
            .await?;
    }
    // Image-only services are unchanged.
    db.execute_unprepared(&insert(
        "image-service",
        "service",
        "'{}'::jsonb",
        "'infra-app'",
    ))
    .await?;
    // Plain projects need no provenance.
    db.execute_unprepared(&insert("plain-server", "server", "NULL", "NULL"))
        .await?;

    // A release without provenance is still not a regular project's to carry.
    for (case, template_slug) in [("null", "NULL"), ("blank", "'   '")] {
        for project_type in ["server", "static"] {
            let slug = format!("orphan-{project_type}-{case}");
            assert!(
                db.execute_unprepared(&insert(&slug, project_type, "'{}'::jsonb", template_slug))
                    .await
                    .is_err(),
                "a {project_type} project with a release and a {case} template slug must be rejected"
            );
        }
    }
    // The service lifecycle keeps its stricter rule.
    assert!(
        db.execute_unprepared(&insert(
            "service-no-release",
            "service",
            "NULL",
            "'infra-app'"
        ))
        .await
        .is_err(),
        "a service project must persist its exact template release"
    );
    assert!(
        db.execute_unprepared(&insert("service-no-slug", "service", "'{}'::jsonb", "NULL"))
            .await
            .is_err(),
        "a service project must name its template"
    );
    // The type vocabulary is closed.
    assert!(
        db.execute_unprepared(&insert("bogus-type", "worker", "NULL", "NULL"))
            .await
            .is_err(),
        "an unknown project type must be rejected"
    );

    // Down restores the original rule and clears the snapshots it forbids,
    // keeping the services themselves and their provenance. Everything
    // registered after the target is reverted with it.
    roll_back_through(&db, target).await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT slug, service_template IS NOT NULL AS has_release, template_slug \
             FROM projects WHERE slug IN ('built-server', 'built-static', 'image-service') \
             ORDER BY slug"
                .to_string(),
        ))
        .await?;
    let state = rows
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "slug")?,
                row.try_get::<bool>("", "has_release")?,
                row.try_get::<Option<String>>("", "template_slug")?,
            ))
        })
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()?;
    assert_eq!(
        state,
        vec![
            (
                "built-server".to_string(),
                false,
                Some("infra-app".to_string())
            ),
            (
                "built-static".to_string(),
                false,
                Some("infra-app".to_string())
            ),
            (
                "image-service".to_string(),
                true,
                Some("infra-app".to_string())
            ),
        ]
    );
    assert!(
        db.execute_unprepared(&insert(
            "late-built",
            "server",
            "'{}'::jsonb",
            "'infra-app'"
        ))
        .await
        .is_err(),
        "after down, a server project cannot carry a release again"
    );

    // And it can be applied again on the reverted schema.
    Migrator::up(&db, None).await?;
    db.execute_unprepared(&insert("rebuilt", "server", "'{}'::jsonb", "'infra-app'"))
        .await?;
    Ok(())
}

#[tokio::test]
async fn test_instantiation_claim_token_migration_is_nullable_and_reversible() -> anyhow::Result<()>
{
    if external_db_configured() {
        println!("Skipping claim token migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping claim token migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261014_000001_add_instantiation_claim_token";
    let steps = steps_back_to(target);

    // Apply everything before the target and store a row, as an upgrade
    // from a database that predates the column would have.
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let user = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO users (name, email, created_at, updated_at) \
             VALUES ('Claim token user', 'claim-token@example.test', now(), now()) \
             RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted user row");
    let user_id: i32 = user.try_get("", "id")?;
    db.execute_unprepared(&format!(
        "INSERT INTO template_instantiations (user_id, idempotency_key, kind, name, plan) \
         VALUES ({user_id}, 'before', 'template', 'Before', '{{}}'::jsonb)"
    ))
    .await?;

    let claim_token_column = || {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_name = 'template_instantiations' AND column_name = 'claim_token'"
                .to_string(),
        ))
    };
    assert!(claim_token_column().await?.is_empty());

    Migrator::up(&db, Some(1)).await?;
    let columns = claim_token_column().await?;
    assert_eq!(columns.len(), 1, "the column must exist after up");
    assert_eq!(columns[0].try_get::<String>("", "is_nullable")?, "YES");
    // The row stored before the column exists carries no token.
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT claim_token FROM template_instantiations WHERE idempotency_key = 'before'"
                .to_string(),
        ))
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<Option<String>>("", "claim_token")?, None);

    // Only the target was applied above (`up(Some(1))`), so one step reverts
    // exactly it. `steps` counts the migrations registered after it too;
    // rolling back that many would also undo migrations *before* the target
    // (including the one that creates `template_instantiations`) as soon as
    // another migration is appended.
    Migrator::down(&db, Some(1)).await?;
    assert!(
        claim_token_column().await?.is_empty(),
        "the column must be gone after down"
    );
    // The stored row survives the round trip.
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM template_instantiations WHERE idempotency_key = 'before'".to_string(),
        ))
        .await?;
    assert_eq!(rows.len(), 1);

    Migrator::up(&db, None).await?;
    assert_eq!(claim_token_column().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn test_managed_monitor_migrations_never_demote_ambiguous_ownership() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping managed-monitor migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping managed-monitor migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260831_000002_add_managed_status_monitors";
    let correction = "m20260904_000001_reset_ambiguous_managed_status_monitors";
    let migrations = Migrator::migrations();
    let pre_target_count = migrations
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    let correction_position = migrations
        .iter()
        .position(|migration| migration.name() == correction)
        .unwrap_or_else(|| panic!("migration {correction} not found in Migrator"));
    let post_target_to_correction_count = correction_position
        .checked_sub(pre_target_count)
        .unwrap_or_else(|| panic!("migration {correction} must follow {target}"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert_eq!(managed_monitor_schema_state(&db).await?, (false, false));

    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('monitor-test', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'monitor-test')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'monitor-test-production', 'monitor.test', '[]', now(), now(), id \
         FROM projects WHERE slug = 'monitor-test'",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', 60, true, now(), now() FROM environments \
         WHERE subdomain = 'monitor-test-production'",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         SELECT project_id, id, 'Custom readiness', 'web', 60, true, now(), now() FROM environments \
         WHERE subdomain = 'monitor-test-production'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(managed_monitor_schema_state(&db).await?, (true, true));
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT name, is_managed FROM status_monitors ORDER BY name".to_string(),
        ))
        .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].try_get::<String>("", "name")?, "Custom readiness");
    assert!(!rows[0].try_get::<bool>("", "is_managed")?);
    assert_eq!(rows[1].try_get::<String>("", "name")?, "production Monitor");
    assert!(
        !rows[1].try_get::<bool>("", "is_managed")?,
        "an ordinary user-editable name is not durable ownership provenance"
    );

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(managed_monitor_schema_state(&db).await?, (false, false));
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(managed_monitor_schema_state(&db).await?, (true, true));

    db.execute_unprepared(
        "INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'Temps managed', 'web', 60, true, true, now(), now() FROM environments \
         WHERE subdomain = 'monitor-test-production'",
    )
    .await?;

    let duplicate = db
        .execute_unprepared(
            "INSERT INTO status_monitors \
             (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, is_managed, created_at, updated_at) \
             SELECT project_id, id, 'Duplicate managed', 'web', 60, true, true, now(), now() FROM environments \
             WHERE subdomain = 'monitor-test-production'",
        )
        .await;
    assert!(
        duplicate.is_err(),
        "only one managed monitor is allowed per environment"
    );

    db.execute_unprepared("DELETE FROM status_monitors WHERE name = 'Temps managed'")
        .await?;
    db.execute_unprepared(
        "UPDATE status_monitors SET is_managed = TRUE WHERE name = 'production Monitor'",
    )
    .await?;
    assert_eq!(
        db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS count FROM status_monitors WHERE is_managed = TRUE".to_string(),
        ))
        .await?
        .expect("managed monitor count row")
        .try_get::<i64>("", "count")?,
        1,
        "simulate a row with is_managed = TRUE, indistinguishable from either a \
         name-guessed legacy row or a legitimately created managed monitor"
    );

    // m20260904_000001 must NOT touch this row. A name-guessed row and a
    // legitimately-created managed monitor are indistinguishable by any
    // durable field (both use the "{environment} Monitor" naming
    // convention), so blanket-demoting is_managed = TRUE here would also
    // demote real ownership and cause reconciliation to create a duplicate
    // managed monitor on the next boot. See that migration's file comment.
    //
    // Apply through m20260904_000001 specifically, not `None` (every
    // registered migration). This database is already migrated through the
    // target, so the step count is relative to that applied position; later
    // migrations would otherwise become the target of the one-step rollback.
    Migrator::up(&db, Some(post_target_to_correction_count as u32)).await?;
    assert_eq!(managed_monitor_schema_state(&db).await?, (true, true));
    let preserved = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_managed FROM status_monitors WHERE name = 'production Monitor'".to_string(),
        ))
        .await?
        .expect("default-named user monitor remains present");
    assert!(
        preserved.try_get::<bool>("", "is_managed")?,
        "the corrective migration must not demote ownership it cannot verify is ambiguous"
    );

    Migrator::down(&db, Some(1)).await?;
    let after_down = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_managed FROM status_monitors WHERE name = 'production Monitor'".to_string(),
        ))
        .await?
        .expect("default-named user monitor remains present after rollback");
    assert!(
        after_down.try_get::<bool>("", "is_managed")?,
        "rolling back the now-no-op corrective migration must leave ownership untouched"
    );

    Migrator::up(&db, Some(1)).await?;
    let after_up_again = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_managed FROM status_monitors WHERE name = 'production Monitor'".to_string(),
        ))
        .await?
        .expect("default-named user monitor remains present after reapplying migration");
    assert!(after_up_again.try_get::<bool>("", "is_managed")?);
    Ok(())
}

#[tokio::test]
async fn test_managed_monitor_migration_down_restores_state_from_previous_up_implementation(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping managed-monitor mixed-version rollback test: external database configured"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping managed-monitor mixed-version rollback test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    // Apply up through m20260904_000001 specifically (its current no-op
    // up()), not `None` (every registered migration) — otherwise a later
    // migration becomes the target of the `down(&db, Some(1))` call below
    // instead of the one this test means to roll back.
    let target = "m20260904_000001_reset_ambiguous_managed_status_monitors";
    let target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(target_count as u32 + 1)).await?;

    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('monitor-rollback-test', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'monitor-rollback-test')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'monitor-rollback-test-production', 'monitor-rollback.test', '[]', now(), now(), id \
         FROM projects WHERE slug = 'monitor-rollback-test'",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', 60, true, true, now(), now() FROM environments \
         WHERE subdomain = 'monitor-rollback-test-production'",
    )
    .await?;

    // Simulate a database that already ran the previous, destructive up()
    // implementation of this migration before the current no-op fix
    // shipped: it backed up the managed monitor's id and demoted it.
    db.execute_unprepared(
        "CREATE TABLE _temps_m20260904_managed_monitor_ownership_backup ( \
             monitor_id INTEGER PRIMARY KEY REFERENCES status_monitors(id) ON DELETE CASCADE \
         ); \
         INSERT INTO _temps_m20260904_managed_monitor_ownership_backup (monitor_id) \
         SELECT id FROM status_monitors WHERE name = 'production Monitor'; \
         UPDATE status_monitors SET is_managed = FALSE WHERE name = 'production Monitor'",
    )
    .await?;

    Migrator::down(&db, Some(1)).await?;

    let restored = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_managed FROM status_monitors WHERE name = 'production Monitor'".to_string(),
        ))
        .await?
        .expect("previously managed monitor remains present");
    assert!(
        restored.try_get::<bool>("", "is_managed")?,
        "rolling back on the current no-op up() must still restore ownership captured by a \
         previous, destructive up()"
    );

    let backup_table_dropped = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('_temps_m20260904_managed_monitor_ownership_backup') IS NULL AS dropped"
                .to_string(),
        ))
        .await?
        .expect("regclass lookup row")
        .try_get::<bool>("", "dropped")?;
    assert!(
        backup_table_dropped,
        "the backup table must be cleaned up after restoring"
    );

    Ok(())
}

#[tokio::test]
async fn test_legacy_monitor_reconciliation_merges_duplicates_and_preserves_history(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping legacy-monitor reconciliation test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping legacy-monitor reconciliation test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260908_000001_reconcile_legacy_status_monitors";
    let target_position = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    let legacy_ownership_target = "m20260904_000001_reset_ambiguous_managed_status_monitors";
    let legacy_ownership_position = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == legacy_ownership_target)
        .unwrap_or_else(|| panic!("migration {legacy_ownership_target} not found in Migrator"));
    assert!(legacy_ownership_position < target_position);
    let rollback_through_legacy = (target_position - legacy_ownership_position) as u32;
    let reapply_through_target = rollback_through_legacy + 1;
    Migrator::up(&db, Some(target_position as u32)).await?;

    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('monitor-reconcile-test', 'repo', 'owner', '.', 'main', 'nodejs', \
                 now(), now(), 'monitor-reconcile-test'); \
         INSERT INTO environments \
         (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'monitor-reconcile-production', \
                'monitor-reconcile.test', '[]', now(), now(), id \
         FROM projects WHERE slug = 'monitor-reconcile-test'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', '/legacy-health', \
                60, true, false, now() - interval '30 days', now() - interval '30 days' \
         FROM environments WHERE subdomain = 'monitor-reconcile-production'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'Custom API check', 'web', '/custom', \
                120, true, false, now() - interval '20 days', now() - interval '20 days' \
         FROM environments WHERE subdomain = 'monitor-reconcile-production'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', NULL, \
                60, true, false, now() - interval '2 days', now() - interval '2 days' \
         FROM environments WHERE subdomain = 'monitor-reconcile-production'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', '/from-temps-yaml', \
                60, true, true, now() - interval '1 day', now() - interval '1 day' \
         FROM environments WHERE subdomain = 'monitor-reconcile-production'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', '/user-health', \
                90, true, false, now() - interval '10 days', now() - interval '10 days' \
         FROM environments WHERE subdomain = 'monitor-reconcile-production'",
    )
    .await?;

    let monitor_rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, name FROM status_monitors ORDER BY id".to_string(),
        ))
        .await?;
    let canonical_id = monitor_rows[0].try_get::<i32>("", "id")?;
    let repeated_duplicate_id = monitor_rows[2].try_get::<i32>("", "id")?;
    let managed_duplicate_id = monitor_rows[3].try_get::<i32>("", "id")?;
    let explicit_user_monitor_id = monitor_rows[4].try_get::<i32>("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO status_checks (monitor_id, status, checked_at, created_at) VALUES \
             ({canonical_id}, 'operational', now() - interval '3 days', now() - interval '3 days'), \
             ({repeated_duplicate_id}, 'operational', now() - interval '2 days', now() - interval '2 days'), \
             ({managed_duplicate_id}, 'degraded', now() - interval '1 day', now() - interval '1 day'), \
             ({explicit_user_monitor_id}, 'unknown', now() - interval '12 hours', now() - interval '12 hours'); \
         UPDATE status_checks \
         SET error_message = 'Monitor created - awaiting first health check' \
         WHERE monitor_id = {explicit_user_monitor_id}; \
         INSERT INTO status_incidents \
             (project_id, environment_id, monitor_id, title, severity, status, \
              started_at, created_at, updated_at) \
         SELECT project_id, id, {managed_duplicate_id}, 'Deployment health failed', \
                'minor', 'resolved', now() - interval '1 day', \
                now() - interval '1 day', now() - interval '1 day' \
         FROM environments WHERE subdomain = 'monitor-reconcile-production'; \
         CREATE TABLE _temps_m20260904_managed_monitor_ownership_backup ( \
             monitor_id INTEGER PRIMARY KEY REFERENCES status_monitors(id) ON DELETE CASCADE \
         ); \
         INSERT INTO _temps_m20260904_managed_monitor_ownership_backup (monitor_id) \
         VALUES ({canonical_id})"
    ))
    .await?;

    Migrator::up(&db, Some(1)).await?;

    let reconciled = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, name, check_path, is_managed \
             FROM status_monitors ORDER BY id"
                .to_string(),
        ))
        .await?;
    assert_eq!(
        reconciled.len(),
        2,
        "the reserved environment-monitor rows are integrated while the custom monitor remains"
    );
    assert_eq!(reconciled[0].try_get::<i32>("", "id")?, canonical_id);
    assert_eq!(
        reconciled[0].try_get::<String>("", "name")?,
        "production Monitor"
    );
    assert_eq!(
        reconciled[0].try_get::<String>("", "check_path")?,
        "/from-temps-yaml"
    );
    assert!(reconciled[0].try_get::<bool>("", "is_managed")?);
    assert_eq!(
        reconciled[1].try_get::<String>("", "name")?,
        "Custom API check"
    );
    assert!(!reconciled[1].try_get::<bool>("", "is_managed")?);

    let check_count = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT COUNT(*) AS count FROM status_checks WHERE monitor_id = {canonical_id}"
            ),
        ))
        .await?
        .expect("canonical status-check count");
    assert_eq!(check_count.try_get::<i64>("", "count")?, 4);

    let incident_monitor_id = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT monitor_id FROM status_incidents WHERE title = 'Deployment health failed'"
                .to_string(),
        ))
        .await?
        .expect("migrated incident");
    assert_eq!(
        incident_monitor_id.try_get::<i32>("", "monitor_id")?,
        canonical_id
    );

    let reconciliation_backup_exists = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('_temps_m20260908_monitor_duplicate_backup') IS NOT NULL AS present"
                .to_string(),
        ))
        .await?
        .expect("reconciliation backup-table lookup");
    assert!(reconciliation_backup_exists.try_get::<bool>("", "present")?);
    let stale_ownership_backup_retired = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('_temps_m20260904_managed_monitor_ownership_backup') IS NULL AS gone"
                .to_string(),
        ))
        .await?
        .expect("legacy ownership backup lookup");
    assert!(stale_ownership_backup_retired.try_get::<bool>("", "gone")?);

    db.execute_unprepared(&format!(
        "UPDATE status_monitors \
         SET is_active = FALSE, updated_at = now() \
         WHERE id = {canonical_id}"
    ))
    .await?;
    Migrator::down(&db, Some(1)).await?;
    let after_unrelated_update = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT check_path, is_active FROM status_monitors WHERE id = {canonical_id}"),
        ))
        .await?
        .expect("canonical monitor after unrelated-update rollback");
    assert_eq!(
        after_unrelated_update.try_get::<String>("", "check_path")?,
        "/legacy-health"
    );
    assert!(!after_unrelated_update.try_get::<bool>("", "is_active")?);

    Migrator::up(&db, Some(1)).await?;
    let after_unrelated_update_reapply = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT check_path FROM status_monitors WHERE id = {canonical_id}"),
        ))
        .await?
        .expect("canonical monitor after unrelated-update reapply");
    assert_eq!(
        after_unrelated_update_reapply.try_get::<String>("", "check_path")?,
        "/from-temps-yaml"
    );

    db.execute_unprepared(&format!(
        "UPDATE status_monitors \
         SET check_path = '/from-temps-yaml', \
             check_path_revision = check_path_revision + 1, \
             updated_at = now() \
         WHERE id = {canonical_id}"
    ))
    .await?;
    Migrator::down(&db, Some(1)).await?;
    let equal_path_write_after_rollback = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT check_path FROM status_monitors WHERE id = {canonical_id}"),
        ))
        .await?
        .expect("canonical monitor after equal-valued path write and rollback");
    assert_eq!(
        equal_path_write_after_rollback.try_get::<String>("", "check_path")?,
        "/from-temps-yaml"
    );
    Migrator::up(&db, Some(1)).await?;

    db.execute_unprepared(&format!(
        "UPDATE status_monitors \
         SET check_path = '/post-migration-deploy', \
             check_path_revision = check_path_revision + 1, \
             updated_at = now() \
         WHERE id = {canonical_id}"
    ))
    .await?;

    Migrator::down(&db, Some(1)).await?;
    let restored = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, name, check_path, is_managed FROM status_monitors ORDER BY id".to_string(),
        ))
        .await?;
    assert_eq!(restored.len(), 5);
    assert_eq!(restored[0].try_get::<i32>("", "id")?, canonical_id);
    assert_eq!(
        restored[0].try_get::<String>("", "check_path")?,
        "/post-migration-deploy"
    );
    assert!(!restored[0].try_get::<bool>("", "is_managed")?);
    assert_eq!(restored[2].try_get::<i32>("", "id")?, repeated_duplicate_id);
    assert_eq!(restored[3].try_get::<i32>("", "id")?, managed_duplicate_id);
    assert!(restored[3].try_get::<bool>("", "is_managed")?);

    let restored_check_owners = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT monitor_id FROM status_checks ORDER BY checked_at".to_string(),
        ))
        .await?
        .into_iter()
        .map(|row| row.try_get::<i32>("", "monitor_id"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        restored_check_owners,
        vec![
            canonical_id,
            repeated_duplicate_id,
            managed_duplicate_id,
            explicit_user_monitor_id,
        ]
    );
    let restored_incident_owner = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT monitor_id FROM status_incidents WHERE title = 'Deployment health failed'"
                .to_string(),
        ))
        .await?
        .expect("restored incident")
        .try_get::<i32>("", "monitor_id")?;
    assert_eq!(restored_incident_owner, managed_duplicate_id);

    let reconciliation_backup_gone = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('_temps_m20260908_monitor_duplicate_backup') IS NULL AS gone"
                .to_string(),
        ))
        .await?
        .expect("reconciliation backup-table lookup after down");
    assert!(reconciliation_backup_gone.try_get::<bool>("", "gone")?);

    Migrator::down(&db, Some(rollback_through_legacy)).await?;
    let after_legacy_rollback = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, check_path, is_managed FROM status_monitors ORDER BY id".to_string(),
        ))
        .await?;
    assert_eq!(after_legacy_rollback.len(), 5);
    assert!(!after_legacy_rollback[0].try_get::<bool>("", "is_managed")?);
    assert_eq!(
        after_legacy_rollback[0].try_get::<String>("", "check_path")?,
        "/post-migration-deploy"
    );
    assert!(after_legacy_rollback[3].try_get::<bool>("", "is_managed")?);

    Migrator::up(&db, Some(reapply_through_target)).await?;
    let reconciled_after_reapply = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, name, check_path, is_managed FROM status_monitors ORDER BY id".to_string(),
        ))
        .await?;
    assert_eq!(reconciled_after_reapply.len(), 2);
    assert_eq!(
        reconciled_after_reapply[0].try_get::<i32>("", "id")?,
        canonical_id
    );
    assert_eq!(
        reconciled_after_reapply[0].try_get::<String>("", "check_path")?,
        "/post-migration-deploy"
    );
    assert!(reconciled_after_reapply[0].try_get::<bool>("", "is_managed")?);

    db.execute_unprepared(&format!(
        "UPDATE status_monitors \
         SET check_path = NULL, \
             check_path_revision = check_path_revision + 1, \
             updated_at = now() + interval '1 second' \
         WHERE id = {canonical_id}"
    ))
    .await?;
    Migrator::down(&db, Some(1)).await?;
    let cleared_after_target_rollback = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT check_path FROM status_monitors WHERE id = {canonical_id}"),
        ))
        .await?
        .expect("canonical monitor after rolling back reconciliation");
    assert_eq!(
        cleared_after_target_rollback.try_get::<Option<String>>("", "check_path")?,
        None
    );

    Migrator::down(&db, Some(rollback_through_legacy)).await?;
    let cleared_after_legacy_rollback = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT check_path FROM status_monitors WHERE id = {canonical_id}"),
        ))
        .await?
        .expect("canonical monitor after rolling back legacy ownership migration");
    assert_eq!(
        cleared_after_legacy_rollback.try_get::<Option<String>>("", "check_path")?,
        None
    );

    Migrator::up(&db, Some(reapply_through_target)).await?;
    let cleared_after_reapply = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT check_path, is_managed FROM status_monitors WHERE id = {canonical_id}"),
        ))
        .await?
        .expect("canonical monitor after reapplying reconciliation");
    assert_eq!(
        cleared_after_reapply.try_get::<Option<String>>("", "check_path")?,
        None
    );
    assert!(cleared_after_reapply.try_get::<bool>("", "is_managed")?);

    Ok(())
}

/// Re-pointing a duplicate monitor's checks at the canonical monitor updates
/// `status_checks` rows that live in compressed chunks once they are older
/// than the 30-day compression policy. TimescaleDB aborts DML that
/// decompresses more than `max_tuples_decompressed_per_dml_transaction`
/// tuples, so on an install with long uptime history the migration failed and
/// blocked the upgrade. The server here runs with that cap at 1 so a handful
/// of compressed rows reproduces the failure; the migration must lift the cap
/// for its own work and still re-point every check.
#[tokio::test]
async fn test_legacy_monitor_reconciliation_rewrites_compressed_status_checks() -> anyhow::Result<()>
{
    if external_db_configured() {
        println!(
            "Skipping compressed legacy-monitor reconciliation test: external database configured"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
            "-c",
            "timescaledb.max_tuples_decompressed_per_dml_transaction=1",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping compressed legacy-monitor reconciliation test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260908_000001_reconcile_legacy_status_monitors";
    let target_position = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(target_position as u32)).await?;

    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('monitor-compressed-test', 'repo', 'owner', '.', 'main', 'nodejs', \
                 now(), now(), 'monitor-compressed-test'); \
         INSERT INTO environments \
         (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'monitor-compressed-production', \
                'monitor-compressed.test', '[]', now(), now(), id \
         FROM projects WHERE slug = 'monitor-compressed-test'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', '/health', \
                60, true, false, now() - interval '90 days', now() - interval '90 days' \
         FROM environments WHERE subdomain = 'monitor-compressed-production'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_path, \
          check_interval_seconds, is_active, is_managed, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', '/health', \
                60, true, true, now() - interval '60 days', now() - interval '60 days' \
         FROM environments WHERE subdomain = 'monitor-compressed-production'",
    )
    .await?;
    let monitor_rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM status_monitors ORDER BY id".to_string(),
        ))
        .await?;
    let canonical_id = monitor_rows[0].try_get::<i32>("", "id")?;
    let duplicate_id = monitor_rows[1].try_get::<i32>("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO status_checks (monitor_id, status, checked_at, created_at) \
         SELECT {duplicate_id}, 'operational', \
                now() - interval '40 days' - (s * interval '1 minute'), \
                now() - interval '40 days' - (s * interval '1 minute') \
         FROM generate_series(1, 20) s; \
         SELECT compress_chunk(c, if_not_compressed => TRUE) \
         FROM show_chunks('status_checks', older_than => now() - interval '30 days') c"
    ))
    .await?;
    recompress_old_status_checks(&db).await?;

    // SeaORM runs every pending migration in one shared transaction, so the
    // lifted cap must already be back to the server value when up() returns,
    // before that transaction commits. Run up() on a transaction this test
    // owns to read the cap there, then roll back so the real run below still
    // starts from compressed history.
    let reconcile = Migrator::migrations()
        .into_iter()
        .find(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    let txn = db.begin().await?;
    reconcile.up(&SchemaManager::new(&txn)).await?;
    assert_eq!(
        decompression_cap(&txn).await?,
        "1",
        "up() must reset the decompression cap before later migrations share its transaction"
    );
    txn.rollback().await?;

    Migrator::up(&db, Some(1)).await?;

    let owners = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT count(*) FILTER (WHERE monitor_id = {canonical_id}) AS canonical, \
                        count(*) FILTER (WHERE monitor_id = {duplicate_id}) AS duplicate \
                 FROM status_checks"
            ),
        ))
        .await?
        .expect("status_checks owner counts");
    assert_eq!(owners.try_get::<i64>("", "canonical")?, 20);
    assert_eq!(owners.try_get::<i64>("", "duplicate")?, 0);

    // up() decompressed the rows it rewrote. Compress them again so down()
    // also has to rewrite compressed history, as it would on a real install
    // where the compression policy ran between upgrade and rollback.
    recompress_old_status_checks(&db).await?;
    let txn = db.begin().await?;
    reconcile.down(&SchemaManager::new(&txn)).await?;
    assert_eq!(
        decompression_cap(&txn).await?,
        "1",
        "down() must reset the decompression cap before later rollbacks share its transaction"
    );
    txn.rollback().await?;

    Migrator::down(&db, Some(1)).await?;
    let restored = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT count(*) AS count FROM status_checks WHERE monitor_id = {duplicate_id}"
            ),
        ))
        .await?
        .expect("restored duplicate check count");
    assert_eq!(restored.try_get::<i64>("", "count")?, 20);

    Ok(())
}

/// Fully compress every `status_checks` chunk older than the compression
/// policy. Decompressing first turns a partially compressed chunk (one that
/// DML has already touched) back into a fully compressed one.
async fn recompress_old_status_checks(db: &DatabaseConnection) -> anyhow::Result<()> {
    db.execute_unprepared(
        "SELECT decompress_chunk(c, if_compressed => TRUE) \
         FROM show_chunks('status_checks', older_than => now() - interval '30 days') c; \
         SELECT compress_chunk(c) \
         FROM show_chunks('status_checks', older_than => now() - interval '30 days') c",
    )
    .await?;
    let compressed = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) FILTER (WHERE is_compressed) AS compressed \
             FROM timescaledb_information.chunks WHERE hypertable_name = 'status_checks'"
                .to_string(),
        ))
        .await?
        .expect("status_checks chunk count");
    assert!(
        compressed.try_get::<i64>("", "compressed")? > 0,
        "test setup must compress at least one status_checks chunk, otherwise the \
         decompression cap is never exercised"
    );
    Ok(())
}

async fn decompression_cap(conn: &impl ConnectionTrait) -> anyhow::Result<String> {
    let row = conn
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT current_setting('timescaledb.max_tuples_decompressed_per_dml_transaction') \
             AS cap"
                .to_string(),
        ))
        .await?
        .expect("decompression cap lookup");
    Ok(row.try_get::<String>("", "cap")?)
}

#[tokio::test]
async fn test_preview_inclusion_default_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping test_preview_inclusion_default_migration_up_and_down: external database configured"
        );
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping test_preview_inclusion_default_migration_up_and_down: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20260815_000001_default_preview_inclusion_off";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert_eq!(env_var_preview_default(&db).await?, "true");
    assert_eq!(project_secret_preview_default(&db).await?, "false");
    db.execute_unprepared(
        "SET session_replication_role = replica; \
         INSERT INTO env_vars \
             (id, project_id, key, value, created_at, updated_at) \
         VALUES \
             (987654, 987654, 'LEGACY_SECRET', 'encrypted', NOW(), NOW()); \
         INSERT INTO secrets \
             (id, project_id, key, value, include_in_preview, created_at, updated_at) \
         VALUES \
             (987654, 987654, 'LEGACY_FILE_SECRET', 'encrypted', TRUE, NOW(), NOW()), \
             (987655, 987654, 'OPTED_OUT_FILE_SECRET', 'encrypted', FALSE, NOW(), NOW()); \
         SET session_replication_role = origin;",
    )
    .await?;
    assert!(env_var_preview_value(&db, 987654).await?);
    assert!(project_secret_preview_value(&db, 987654).await?);
    assert!(!project_secret_preview_value(&db, 987655).await?);

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(env_var_preview_default(&db).await?, "false");
    assert_eq!(project_secret_preview_default(&db).await?, "false");
    assert!(!env_var_preview_value(&db, 987654).await?);
    assert!(!project_secret_preview_value(&db, 987654).await?);
    assert!(!project_secret_preview_value(&db, 987655).await?);

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(env_var_preview_default(&db).await?, "true");
    assert_eq!(project_secret_preview_default(&db).await?, "false");
    assert!(env_var_preview_value(&db, 987654).await?);
    assert!(project_secret_preview_value(&db, 987654).await?);
    assert!(!project_secret_preview_value(&db, 987655).await?);

    Ok(())
}

/// True when an external database is configured. CI can only *empty* an env
/// var per matrix entry, not unset it, so empty counts as "not configured" —
/// otherwise the skip-guards below would fire in the dedicated migrations
/// lane and this suite would (again) never actually run anywhere.
fn external_db_configured() -> bool {
    std::env::var("TEMPS_TEST_DATABASE_URL")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

async fn session_step_up_column_exists(db: &DatabaseConnection) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (\
                SELECT 1 FROM information_schema.columns \
                WHERE table_schema = 'public' \
                  AND table_name = 'sessions' \
                  AND column_name = 'step_up_expires_at'\
             ) AS present"
                .to_string(),
        ))
        .await?
        .expect("column existence query returns one row");
    Ok(row.try_get::<bool>("", "present")?)
}

#[tokio::test]
async fn test_step_up_session_expiration_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_step_up_session_expiration_migration_up_and_down: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "⏭️  Skipping test_step_up_session_expiration_migration_up_and_down: Docker unavailable ({error})"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20260803_000002_add_step_up_expires_at_to_sessions";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    assert!(!session_step_up_column_exists(&db).await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(session_step_up_column_exists(&db).await?);

    let metadata = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT data_type, is_nullable \
             FROM information_schema.columns \
             WHERE table_schema = 'public' \
               AND table_name = 'sessions' \
               AND column_name = 'step_up_expires_at'"
                .to_string(),
        ))
        .await?
        .expect("step-up expiration column metadata");
    let data_type: String = metadata.try_get("", "data_type")?;
    let is_nullable: String = metadata.try_get("", "is_nullable")?;
    assert_eq!(data_type, "timestamp with time zone");
    assert_eq!(is_nullable, "YES");

    Migrator::down(&db, Some(1)).await?;
    assert!(!session_step_up_column_exists(&db).await?);

    Ok(())
}

async fn dns_generation(db: &DatabaseConnection) -> anyhow::Result<i64> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT current FROM dns_generation WHERE id = 1".to_string(),
        ))
        .await?
        .expect("dns_generation singleton row");
    Ok(row.try_get("", "current")?)
}

/// Workers already at the current DNS generation get nothing from the long
/// poll, so the upgrade that narrows internal names to each node's proxy
/// bumps the counter once; rolling back never lowers it.
#[tokio::test]
async fn test_scoped_dns_refresh_migration_bumps_the_generation_once() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_scoped_dns_refresh_migration_bumps_the_generation_once: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "⏭️  Skipping test_scoped_dns_refresh_migration_bumps_the_generation_once: Docker unavailable ({error})"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20261205_000001_refresh_worker_dns_for_scoped_names";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    // A cluster whose workers all applied generation 41.
    db.execute_unprepared("UPDATE dns_generation SET current = 41 WHERE id = 1")
        .await?;
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(dns_generation(&db).await?, 42);

    roll_back_through(&db, target).await?;
    assert_eq!(dns_generation(&db).await?, 42, "down never lowers it");

    Ok(())
}

#[tokio::test]
async fn test_snapshot_digest_index_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping test_snapshot_digest_index_migration_up_and_down: external database configured"
        );
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping test_snapshot_digest_index_migration_up_and_down: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20260829_000001_allow_duplicate_ready_snapshot_digests";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    Migrator::up(&db, Some(1)).await?;

    let index = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT i.indisunique AS is_unique \
             FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid \
             WHERE c.relname = 'idx_sandbox_snapshots_digest_ready'"
                .to_string(),
        ))
        .await?
        .expect("snapshot digest index exists after migration up");
    assert!(!index.try_get::<bool>("", "is_unique")?);

    db.execute_unprepared(
        "SET session_replication_role = replica; \
         INSERT INTO sandbox_snapshots \
             (public_id, user_id, status, backend, content_digest, content_path) \
         VALUES \
             ('snap_migration_a', 987654, 'ready', 'docker', 'shared-digest', '/tmp/a'), \
             ('snap_migration_b', 987654, 'ready', 'docker', 'shared-digest', '/tmp/a'); \
         SET session_replication_role = origin;",
    )
    .await?;

    let downgrade_error = Migrator::down(&db, Some(1))
        .await
        .expect_err("downgrade must reject duplicate ready digests");
    assert!(
        downgrade_error
            .to_string()
            .contains("cannot restore unique snapshot digest index"),
        "unexpected downgrade error: {downgrade_error}"
    );

    db.execute_unprepared("DELETE FROM sandbox_snapshots WHERE public_id = 'snap_migration_b'")
        .await?;
    Migrator::down(&db, Some(1)).await?;

    let duplicate_insert = db
        .execute_unprepared(
            "SET session_replication_role = replica; \
             INSERT INTO sandbox_snapshots \
                 (public_id, user_id, status, backend, content_digest, content_path) \
             VALUES \
                 ('snap_migration_c', 987654, 'ready', 'docker', 'shared-digest', '/tmp/a');",
        )
        .await;
    assert!(
        duplicate_insert.is_err(),
        "downgrade must restore the unique ready-digest index"
    );

    Ok(())
}

async fn column_is_nullable(
    db: &DatabaseConnection,
    table: &str,
    column: &str,
) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
            [table.into(), column.into()],
        ))
        .await?
        .unwrap_or_else(|| panic!("{table}.{column} must exist"));
    Ok(row.try_get::<String>("", "is_nullable")? == "YES")
}

/// ADR-040 phase 1. Three things must hold after `up()`:
/// the new key table exists with a UNIQUE `public_key` index; the four
/// analytics scope columns are nullable (the entity models already decode them
/// as `Option<i32>`); and any pre-existing `0` sentinel in
/// `session_replay_sessions` has been normalized to NULL.
///
/// `down()` is deliberately **not** a full inverse — it drops the table and
/// leaves the columns nullable, because restoring `NOT NULL` would fail against
/// rows that legitimately hold NULL once the feature has been used. That
/// asymmetry is asserted here so nobody "fixes" it later.
#[tokio::test]
async fn test_analytics_ingest_keys_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping test_analytics_ingest_keys_migration_up_and_down: external database configured"
        );
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping test_analytics_ingest_keys_migration_up_and_down: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20260831_000001_create_analytics_ingest_keys";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    // Before: the columns are NOT NULL, which is what makes the `unwrap_or(0)`
    // sentinel and the 204 drops load-bearing.
    assert!(!column_is_nullable(&db, "performance_metrics", "environment_id").await?);
    assert!(!column_is_nullable(&db, "session_replay_sessions", "deployment_id").await?);
    assert!(!column_is_nullable(&db, "events", "environment_id").await?);

    // Real parent rows — the FKs on session_replay_sessions are `NOT NULL`
    // and enforced at this point.
    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('ingest-key-proj', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), \
                 'ingest-key-proj-slug')",
    )
    .await?;
    let proj_id: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM projects WHERE slug = 'ingest-key-proj-slug'".to_string(),
        ))
        .await?
        .expect("project row")
        .try_get("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, \
         created_at, updated_at, project_id) \
         VALUES ('production', 'prod', 'prod', 'ingest-key.example.test', '[]', \
                 now(), now(), {proj_id})"
    ))
    .await?;
    let env_id: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT id FROM environments WHERE project_id = {proj_id}"),
        ))
        .await?
        .expect("environment row")
        .try_get("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO visitor (visitor_id, first_seen, last_seen, project_id, environment_id) \
         VALUES ('visitor-ingest-key-fixture', now(), now(), {proj_id}, {env_id})"
    ))
    .await?;
    let visitor_id: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM visitor WHERE visitor_id = 'visitor-ingest-key-fixture'".to_string(),
        ))
        .await?
        .expect("visitor row")
        .try_get("", "id")?;

    // Plant a `0`-sentinel row the way an instance that once ran without the
    // scope FKs would hold it — that is precisely the case the migration's
    // normalization step exists for, so the triggers are disabled to reproduce
    // it and restored immediately afterwards.
    db.execute_unprepared("ALTER TABLE session_replay_sessions DISABLE TRIGGER ALL")
        .await?;
    db.execute_unprepared(&format!(
        "INSERT INTO session_replay_sessions \
             (session_replay_id, visitor_id, project_id, environment_id, deployment_id, is_active) \
         VALUES ('session-ingest-key-fixture', {visitor_id}, {proj_id}, 0, 0, true)"
    ))
    .await?;
    db.execute_unprepared("ALTER TABLE session_replay_sessions ENABLE TRIGGER ALL")
        .await?;

    Migrator::up(&db, Some(1)).await?;

    for (table, column) in [
        ("performance_metrics", "environment_id"),
        ("performance_metrics", "deployment_id"),
        ("session_replay_sessions", "environment_id"),
        ("session_replay_sessions", "deployment_id"),
        ("events", "environment_id"),
        ("events", "deployment_id"),
    ] {
        assert!(
            column_is_nullable(&db, table, column).await?,
            "{table}.{column} must be nullable after the migration"
        );
    }

    let sentinel_rows = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS remaining FROM session_replay_sessions \
             WHERE environment_id = 0 OR deployment_id = 0"
                .to_string(),
        ))
        .await?
        .expect("count query returns a row");
    assert_eq!(
        sentinel_rows.try_get::<i64>("", "remaining")?,
        0,
        "the `0` sentinel must be normalized to NULL"
    );

    let public_key_index = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT i.indisunique AS is_unique \
             FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid \
             WHERE c.relname = 'idx_analytics_ingest_keys_public_key'"
                .to_string(),
        ))
        .await?
        .expect("public_key index exists after migration up");
    assert!(
        public_key_index.try_get::<bool>("", "is_unique")?,
        "public_key must be UNIQUE — a duplicate would make key->project ambiguous"
    );

    // A project-scoped key (NULL environment_id) must be insertable.
    db.execute_unprepared(&format!(
        "INSERT INTO analytics_ingest_keys (project_id, public_key) \
         VALUES ({proj_id}, 'pa_migration_fixture')"
    ))
    .await?;

    let duplicate_key = db
        .execute_unprepared(&format!(
            "INSERT INTO analytics_ingest_keys (project_id, public_key) \
             VALUES ({proj_id}, 'pa_migration_fixture')"
        ))
        .await;
    assert!(
        duplicate_key.is_err(),
        "a duplicate public_key must be rejected"
    );

    Migrator::down(&db, Some(1)).await?;

    let table_exists = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('public.analytics_ingest_keys') IS NOT NULL AS present".to_string(),
        ))
        .await?
        .expect("regclass query returns a row");
    assert!(
        !table_exists.try_get::<bool>("", "present")?,
        "down() must drop analytics_ingest_keys"
    );

    // Deliberate asymmetry: the columns stay nullable. Restoring NOT NULL would
    // fail against legitimately-NULL rows, and deleting them would destroy
    // analytics history.
    for (table, column) in [
        ("performance_metrics", "environment_id"),
        ("performance_metrics", "deployment_id"),
        ("session_replay_sessions", "environment_id"),
        ("session_replay_sessions", "deployment_id"),
        ("events", "environment_id"),
        ("events", "deployment_id"),
    ] {
        assert!(
            column_is_nullable(&db, table, column).await?,
            "{table}.{column} must stay nullable after down() — see ADR-040 §6"
        );
    }

    Ok(())
}

/// Test that migrations can be applied successfully
#[tokio::test]
async fn test_migration_up() -> anyhow::Result<()> {
    // Skip this test if TEMPS_TEST_DATABASE_URL is set
    // (external databases may already have migrations applied)
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_migration_up: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }

    // Start TimescaleDB container
    let postgres_container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");

    let port = postgres_container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get postgres port");

    // Create database connection string
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;

    // Run migrations
    let result = Migrator::up(&db, None).await;

    match result {
        Ok(_) => {
            println!("✅ Migration up succeeded");

            // Verify that key tables exist
            verify_tables_exist(&db).await?;

            Ok(())
        }
        Err(e) => {
            eprintln!("❌ Migration up failed: {}", e);
            Err(anyhow::Error::from(e))
        }
    }
}

#[tokio::test]
async fn test_secure_sns_migration_upgrades_applied_global_suppression_schema() -> anyhow::Result<()>
{
    if external_db_configured() {
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping secure SNS migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20260714_000001_secure_sns_email_events";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .expect("secure SNS migration must be registered");
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    db.execute_unprepared(
        r#"
        INSERT INTO email_providers (name, provider_type, region, credentials)
            VALUES ('legacy-migration-test', 'ses', 'us-east-1', 'test');
        INSERT INTO email_domains (provider_id, domain)
            SELECT id, domain
            FROM email_providers
            CROSS JOIN (VALUES
                ('legacy-one.example'), ('legacy-two.example')
            ) AS domains(domain)
            WHERE name = 'legacy-migration-test';
        "#,
    )
    .await?;

    // Reproduce the exact schema #296 installed before this PR changed it.
    db.execute_unprepared(
        r#"
        DROP INDEX IF EXISTS idx_suppressed_recipients_domain_email;
        ALTER TABLE suppressed_recipients ALTER COLUMN domain_id DROP NOT NULL;
        ALTER TABLE suppressed_recipients
            DROP CONSTRAINT IF EXISTS suppressed_recipients_domain_id_fkey;
        ALTER TABLE suppressed_recipients
            ADD CONSTRAINT suppressed_recipients_domain_id_fkey
            FOREIGN KEY (domain_id) REFERENCES email_domains(id) ON DELETE SET NULL;
        CREATE UNIQUE INDEX idx_suppressed_recipients_email
            ON suppressed_recipients (email);
        INSERT INTO suppressed_recipients (email, reason, domain_id)
            VALUES ('legacy-unscoped@example.com', 'bounced', NULL);
        "#,
    )
    .await?;

    Migrator::up(&db, None).await?;

    let nullable = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_schema = current_schema() \
               AND table_name = 'suppressed_recipients' \
               AND column_name = 'domain_id'"
                .to_string(),
        ))
        .await?
        .expect("domain_id schema row");
    let is_nullable: String = nullable.try_get("", "is_nullable")?;
    assert_eq!(is_nullable, "NO");

    let legacy_count = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM suppressed_recipients \
             WHERE domain_id IS NULL"
                .to_string(),
        ))
        .await?
        .expect("legacy suppression count");
    let count: i32 = legacy_count.try_get("", "count")?;
    assert_eq!(count, 0, "unscoped suppressions must gain domain ownership");

    let expanded_count = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM suppressed_recipients \
             WHERE email = 'legacy-unscoped@example.com'"
                .to_string(),
        ))
        .await?
        .expect("expanded legacy suppression count");
    let count: i32 = expanded_count.try_get("", "count")?;
    assert_eq!(
        count, 2,
        "legacy global suppression must cover every existing domain"
    );

    let index = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT indexdef FROM pg_indexes \
             WHERE schemaname = current_schema() \
               AND indexname = 'idx_suppressed_recipients_domain_email'"
                .to_string(),
        ))
        .await?
        .expect("domain-scoped unique index");
    let indexdef: String = index.try_get("", "indexdef")?;
    assert!(indexdef.contains("UNIQUE"));
    assert!(indexdef.contains("domain_id, email"));

    // The legacy global unique index must be gone: the same recipient can be
    // suppressed independently for two sending domains.
    db.execute_unprepared(
        r#"
        INSERT INTO email_providers (name, provider_type, region, credentials)
            VALUES ('migration-test', 'ses', 'us-east-1', 'test');
        INSERT INTO email_domains (provider_id, domain)
            SELECT id, domain
            FROM email_providers
            CROSS JOIN (VALUES ('one.example'), ('two.example')) AS domains(domain)
            WHERE name = 'migration-test';
        INSERT INTO suppressed_recipients (email, reason, domain_id)
            SELECT 'shared@example.com', 'bounced', id
            FROM email_domains
            WHERE domain IN ('one.example', 'two.example');

        WITH inserted_email AS (
            INSERT INTO emails (
                domain_id, from_address, to_addresses, subject,
                provider_message_id
            )
            SELECT id, 'sender@one.example', '["shared@example.com"]'::jsonb,
                   'migration rollback test', 'ses-message-id'
            FROM email_domains
            WHERE domain = 'one.example'
            RETURNING id
        )
        INSERT INTO email_events (
            email_id, event_type, provider_message_id, recipient,
            idempotency_key
        )
        SELECT id, 'bounced', 'ses-message-id', recipient, idempotency_key
        FROM inserted_email
        CROSS JOIN (VALUES
            ('first@example.com', repeat('a', 64)),
            ('second@example.com', repeat('b', 64))
        ) AS events(recipient, idempotency_key);
        "#,
    )
    .await?;

    let scoped_count = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM suppressed_recipients \
             WHERE email = 'shared@example.com'"
                .to_string(),
        ))
        .await?
        .expect("domain-scoped suppression count");
    let count: i32 = scoped_count.try_get("", "count")?;
    assert_eq!(count, 2);

    // Registry order is authoritative. Older-named migrations can be appended
    // after a shipped migration, so lexical version comparisons are unsafe.
    roll_back_through(&db, "m20260714_000001_secure_sns_email_events").await?;

    let rollback_counts = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT \
                (SELECT count(*)::int FROM suppressed_recipients \
                 WHERE email = 'shared@example.com') AS suppressions, \
                (SELECT count(*)::int FROM email_events \
                 WHERE provider_message_id = 'ses-message-id') AS correlated_events, \
                (SELECT count(*)::int FROM email_events \
                 WHERE provider_message_id IS NULL) AS uncorrelated_events"
                .to_string(),
        ))
        .await?
        .expect("rollback compatibility counts");
    let suppressions: i32 = rollback_counts.try_get("", "suppressions")?;
    let correlated_events: i32 = rollback_counts.try_get("", "correlated_events")?;
    let uncorrelated_events: i32 = rollback_counts.try_get("", "uncorrelated_events")?;
    assert_eq!(
        suppressions, 1,
        "legacy global suppression must be restored"
    );
    assert_eq!(correlated_events, 1, "legacy correlation must stay unique");
    assert_eq!(
        uncorrelated_events, 1,
        "duplicate event rows must be retained"
    );

    Ok(())
}

/// Test that migrations can be rolled back successfully
#[tokio::test]
async fn test_migration_down() -> anyhow::Result<()> {
    // Skip this test if TEMPS_TEST_DATABASE_URL is set
    // (running down migrations would destroy data in external database)
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_migration_down: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }

    // Start TimescaleDB container
    let postgres_container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");

    let port = postgres_container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get postgres port");

    // Create database connection string
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;

    // First apply migrations
    Migrator::up(&db, None)
        .await
        .expect("Failed to apply migrations");

    // Then roll them back
    let result = Migrator::down(&db, None).await;

    match result {
        Ok(_) => {
            println!("✅ Migration down succeeded");

            // Verify that tables are dropped
            verify_tables_dropped(&db).await?;

            Ok(())
        }
        Err(e) => {
            eprintln!("❌ Migration down failed: {}", e);
            Err(anyhow::Error::from(e))
        }
    }
}

/// Test migration status
#[tokio::test]
async fn test_migration_status() -> anyhow::Result<()> {
    // Skip this test if TEMPS_TEST_DATABASE_URL is set
    // (external databases may already have migrations applied)
    if external_db_configured() {
        println!("⏭️  Skipping test_migration_status: using external database via TEMPS_TEST_DATABASE_URL");
        return Ok(());
    }

    // Start TimescaleDB container
    let postgres_container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");

    let port = postgres_container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get postgres port");

    // Create database connection string
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;

    // Check status before migrations
    let status_before = Migrator::get_pending_migrations(&db).await?;
    assert!(!status_before.is_empty(), "Should have pending migrations");

    // Apply migrations
    Migrator::up(&db, None).await?;

    // Check status after migrations
    let status_after = Migrator::get_pending_migrations(&db).await?;
    assert!(
        status_after.is_empty(),
        "Should have no pending migrations after up"
    );

    // Note: Migrator::fresh doesn't work well with TimescaleDB extensions
    // So we skip the fresh test for now

    println!("✅ Migration status operations succeeded");
    Ok(())
}

/// Test that pgvector extension is properly handled
#[tokio::test]
async fn test_pgvector_extension() -> anyhow::Result<()> {
    // Start TimescaleDB container
    let postgres_container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");

    let port = postgres_container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get postgres port");

    // Create database connection string
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;

    // Apply migrations (this should handle pgvector gracefully)
    Migrator::up(&db, None).await?;

    // Check if pgvector extension exists
    let has_vector = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS(SELECT 1 FROM pg_extension WHERE extname = 'vector')".to_string(),
        ))
        .await?;

    let has_vector_ext = has_vector
        .and_then(|row| row.try_get::<bool>("", "exists").ok())
        .unwrap_or(false);

    if has_vector_ext {
        println!("✅ pgvector extension is available and properly handled");

        // Verify that error_groups table has vector embedding column
        let result = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT data_type FROM information_schema.columns WHERE table_name = 'error_groups' AND column_name = 'embedding'".to_string(),
            ))
            .await;

        if let Ok(Some(row)) = result {
            let data_type: String = row.try_get("", "data_type").unwrap_or_default();
            assert!(
                data_type.contains("USER-DEFINED") || data_type.contains("vector"),
                "Expected vector type for embedding column, got: {}",
                data_type
            );
            println!("✅ Vector embedding column properly created");
        }
    } else {
        println!("ℹ️  pgvector extension not available, fallback to text column handled");

        // Verify that error_groups table has text embedding column
        let result = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT data_type FROM information_schema.columns WHERE table_name = 'error_groups' AND column_name = 'embedding'".to_string(),
            ))
            .await;

        if let Ok(Some(row)) = result {
            let data_type: String = row.try_get("", "data_type").unwrap_or_default();
            assert_eq!(
                data_type, "text",
                "Expected text type for embedding column fallback, got: {}",
                data_type
            );
            println!("✅ Text embedding column fallback properly created");
        }
    }

    Ok(())
}

/// Test specific table creation and constraints
#[tokio::test]
async fn test_table_constraints() -> anyhow::Result<()> {
    // Skip this test if TEMPS_TEST_DATABASE_URL is set
    // (external databases may already have migrations applied)
    if external_db_configured() {
        println!("⏭️  Skipping test_table_constraints: using external database via TEMPS_TEST_DATABASE_URL");
        return Ok(());
    }

    // Start TimescaleDB container
    let postgres_container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");

    let port = postgres_container
        .get_host_port_ipv4(5432)
        .await
        .expect("Failed to get postgres port");

    // Create database connection string
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;

    // Apply migrations
    Migrator::up(&db, None).await?;

    // Test foreign key constraints
    verify_foreign_keys(&db).await?;

    // Test indexes
    verify_indexes(&db).await?;

    // Test unique constraints
    verify_unique_constraints(&db).await?;

    println!("✅ Table constraints verified successfully");
    Ok(())
}

async fn verify_tables_exist(db: &DatabaseConnection) -> anyhow::Result<()> {
    let tables = vec![
        "users",
        "projects",
        "environments",
        "deployments",
        "visitor",
        "ip_geolocations",
        "session_replay_sessions",
        "error_groups",
        "error_events",
        "project_dsns",
        // m20260427_000001_add_compute_network
        "network_config",
        // m20260427_000002_add_dns_service_endpoints
        "service_endpoints",
        "node_dns_state",
        "dns_generation",
        // m20260810_000001_create_cloud_backup_mirror_states
        "cloud_backup_mirror_states",
        "cloud_backup_mirror_cursors",
        // m20260901_000002_create_cloud_telemetry_backfills
        "cloud_telemetry_backfills",
        // m20260901_000004_create_cloud_span_outbox (renamed to cloud_telemetry_outbox
        // by m20260903_000001_generalize_cloud_telemetry_outbox)
        "cloud_telemetry_outbox",
        // m20260901_000006_create_telemetry_write_ledger
        "project_telemetry_write_intervals",
        "telemetry_gap_windows",
        // m20260901_000007_create_cloud_telemetry_bulk_jobs
        "cloud_telemetry_bulk_jobs",
        "cloud_telemetry_bulk_job_projects",
    ];

    for table in tables {
        let result = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = '{}')",
                    table
                ),
            ))
            .await?;

        if let Some(row) = result {
            let exists: bool = row.try_get("", "exists")?;
            assert!(exists, "Table {} should exist after migration up", table);
        }
    }

    for (column, default_fragment) in [
        ("proxied_by_default", "false"),
        ("generated_hostname_mode", "standard"),
        ("sync_generated_records", "false"),
    ] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT is_nullable, column_default FROM information_schema.columns \
                     WHERE table_schema = current_schema() \
                       AND table_name = 'dns_managed_domains' \
                       AND column_name = '{column}'"
                ),
            ))
            .await?
            .unwrap_or_else(|| panic!("dns_managed_domains.{column} should exist"));
        let nullable: String = row.try_get("", "is_nullable")?;
        let default: String = row.try_get("", "column_default")?;
        assert_eq!(nullable, "NO", "{column} must be non-null");
        assert!(
            default.contains(default_fragment),
            "{column} default {default:?} should contain {default_fragment:?}"
        );
    }

    println!("✅ All expected tables exist");
    Ok(())
}

async fn verify_tables_dropped(db: &DatabaseConnection) -> anyhow::Result<()> {
    let tables = vec![
        // cloud-funnel PR tables — FK ordering: children before parents
        "cloud_telemetry_bulk_job_projects",
        "cloud_telemetry_bulk_jobs",
        "project_telemetry_write_intervals",
        "telemetry_gap_windows",
        // After full down, m20260903_000001 reverses the rename back to
        // cloud_span_outbox, then m20260901_000004 drops it.
        // Neither name should exist after a complete rollback.
        "cloud_telemetry_outbox",
        "cloud_span_outbox",
        "cloud_telemetry_backfills",
        "cloud_backup_mirror_cursors",
        "cloud_backup_mirror_states",
        // core tables
        "project_dsns",
        "error_events",
        "error_groups",
        "session_replay_sessions",
        "ip_geolocations",
        "visitor",
        "deployments",
        "environments",
        "projects",
        "users",
    ];

    for table in tables {
        let result = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT FROM information_schema.tables WHERE table_name = '{}')",
                    table
                ),
            ))
            .await?;

        if let Some(row) = result {
            let exists: bool = row.try_get("", "exists")?;
            assert!(
                !exists,
                "Table {} should not exist after migration down",
                table
            );
        }
    }

    println!("✅ All tables properly dropped");
    Ok(())
}

async fn verify_foreign_keys(db: &DatabaseConnection) -> anyhow::Result<()> {
    // The telemetry tables' foreign keys into the project delete cascade are
    // dropped after the migrations, by `temps_schema`'s post-migration step,
    // never inside one: on a hypertable the drop locks every chunk, and in a
    // migration's single transaction that ran PostgreSQL out of lock slots
    // (m20261105_000001_project_data_purges). The migrations alone leave them.
    for (table, constraint) in [
        ("error_events", "fk_error_events_error_group_id"),
        ("error_events", "fk_error_events_project_id"),
        ("proxy_logs", "fk_proxy_logs_project"),
        ("events", "fk_events_deployment_id"),
    ] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT EXISTS (SELECT 1 FROM information_schema.table_constraints WHERE constraint_name = '{}' AND table_name = '{}' AND constraint_type = 'FOREIGN KEY')", constraint, table),
            ))
            .await?;
        if let Some(row) = row {
            let exists: bool = row.try_get("", "exists")?;
            assert!(
                exists,
                "Foreign key constraint {} on {} must be left to the post-migration step, not dropped inside a migration",
                constraint, table
            );
        }
    }

    // Check some key foreign key constraints exist
    let fk_constraints = vec![
        ("error_groups", "fk_error_groups_project_id"),
        ("project_dsns", "fk_project_dsns_project"),
    ];

    for (table, constraint) in fk_constraints {
        let result = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT EXISTS (SELECT 1 FROM information_schema.table_constraints WHERE constraint_name = '{}' AND table_name = '{}' AND constraint_type = 'FOREIGN KEY')", constraint, table),
            ))
            .await?;

        if let Some(row) = result {
            let exists: bool = row.try_get("", "exists")?;
            assert!(
                exists,
                "Foreign key constraint {} should exist on table {}",
                constraint, table
            );
        }
    }

    println!("✅ Foreign key constraints verified");
    Ok(())
}

async fn verify_indexes(db: &DatabaseConnection) -> anyhow::Result<()> {
    // Check some key indexes exist
    // error_events is a hypertable: the migration replaces its simple
    // single-column indexes with composite time-series indexes, so those
    // are the ones that must exist post-migration.
    let indexes = vec![
        "idx_error_events_project_timestamp",
        "idx_error_events_group_timestamp",
        "idx_error_groups_project_id",
        "idx_project_dsns_public_key",
    ];

    for index in indexes {
        let result = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE indexname = '{}')",
                    index
                ),
            ))
            .await?;

        if let Some(row) = result {
            let exists: bool = row.try_get("", "exists")?;
            assert!(exists, "Index {} should exist", index);
        }
    }

    println!("✅ Indexes verified");
    Ok(())
}

async fn verify_unique_constraints(db: &DatabaseConnection) -> anyhow::Result<()> {
    // Check unique constraints on critical fields
    let result = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.table_constraints WHERE constraint_name LIKE '%project_dsns_public_key%' AND constraint_type = 'UNIQUE')".to_string(),
        ))
        .await?;

    if let Some(row) = result {
        let exists: bool = row.try_get("", "exists")?;
        assert!(
            exists,
            "Unique constraint on project_dsns.public_key should exist"
        );
    }

    println!("✅ Unique constraints verified");
    Ok(())
}

// ---------------------------------------------------------------------------
// Compute-network migration (m20260427_000001) coverage.
//
// We verify the migration end-to-end: columns exist on `nodes`, the
// singleton `network_config` table is created with the default row, the
// CHECK constraints behave correctly (transport must be vxlan/native, id
// must equal 1), and the partial-unique index on nodes.compute_cidr lets
// multiple NULLs coexist while rejecting duplicate non-NULL values.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_compute_network_migration() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("⏭️  Skipping test_compute_network_migration: external database in use");
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;
    Migrator::up(&db, None).await?;

    // ----- nodes.compute_cidr + underlay_address columns exist -----
    for col in ["compute_cidr", "underlay_address"] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_name = 'nodes' AND column_name = '{}')",
                    col
                ),
            ))
            .await?
            .expect("query returns one row");
        let exists: bool = row.try_get("", "exists")?;
        assert!(exists, "nodes.{} must exist after migration", col);
    }

    // ----- partial-unique index lets multiple NULLs coexist, but not duplicates -----
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
         labels, capacity, compute_cidr) \
         VALUES \
            ('a', 'h1', '127.0.0.1', '10.0.0.1', 'worker', 'pending', '{}', '{}', NULL), \
            ('b', 'h2', '127.0.0.2', '10.0.0.2', 'worker', 'pending', '{}', '{}', NULL), \
            ('c', 'h3', '127.0.0.3', '10.0.0.3', 'worker', 'pending', '{}', '{}', '172.20.5.0/24')",
    )
    .await?;
    let dup = db
        .execute_unprepared(
            "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
             labels, capacity, compute_cidr) VALUES \
             ('d', 'h4', '127.0.0.4', '10.0.0.4', 'worker', 'pending', '{}', '{}', '172.20.5.0/24')",
        )
        .await;
    assert!(
        dup.is_err(),
        "duplicate compute_cidr must be rejected, got {:?}",
        dup
    );

    // ----- network_config singleton row exists with defaults -----
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, compute_pool_cidr, subnet_prefix_len, transport, vxlan_vni, \
             vxlan_port, underlay_mtu FROM network_config"
                .to_string(),
        ))
        .await?
        .expect("network_config singleton row must be present");
    let id: i32 = row.try_get("", "id")?;
    let pool: String = row.try_get("", "compute_pool_cidr")?;
    let prefix: i32 = row.try_get("", "subnet_prefix_len")?;
    let transport: String = row.try_get("", "transport")?;
    let vni: i32 = row.try_get("", "vxlan_vni")?;
    let port: i32 = row.try_get("", "vxlan_port")?;
    let mtu: i32 = row.try_get("", "underlay_mtu")?;
    assert_eq!(id, 1);
    // ADR 056: a new cluster starts outside Docker's default address pools.
    assert_eq!(pool, "10.202.0.0/16");
    assert_eq!(prefix, 24);
    assert_eq!(transport, "vxlan");
    // ADR 062: a cluster with no node yet gets its own random network ID.
    assert!(
        (4096..=0x00FF_FFFF).contains(&vni),
        "a new cluster must get a random VXLAN network ID, got {vni}"
    );
    assert_eq!(port, 4789);
    assert_eq!(mtu, 1500);

    // ----- CHECK keeps the network ID within 24 bits -----
    for bad in ["0", "16777216"] {
        let result = db
            .execute_unprepared(&format!(
                "UPDATE network_config SET vxlan_vni = {bad} WHERE id = 1"
            ))
            .await;
        assert!(result.is_err(), "vxlan_vni = {bad} must be rejected");
    }

    // ----- CHECK (id = 1) prevents inserting a second row -----
    let second = db
        .execute_unprepared(
            "INSERT INTO network_config (id, compute_pool_cidr, subnet_prefix_len, \
             transport, vxlan_vni, vxlan_port, underlay_mtu) \
             VALUES (2, '10.0.0.0/16', 24, 'vxlan', 42, 4789, 1500)",
        )
        .await;
    assert!(
        second.is_err(),
        "network_config must be a singleton (id = 1), got {:?}",
        second
    );

    // ----- CHECK on transport rejects unknown values -----
    let bad_transport = db
        .execute_unprepared("UPDATE network_config SET transport = 'gre' WHERE id = 1")
        .await;
    assert!(
        bad_transport.is_err(),
        "transport must be one of (vxlan, native), got {:?}",
        bad_transport
    );

    // ----- valid transport update succeeds -----
    db.execute_unprepared("UPDATE network_config SET transport = 'native' WHERE id = 1")
        .await?;

    println!("✅ compute network migration verified");
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal-DNS migration (m20260427_000002) coverage. ADR-011.
//
// Verifies the migration end-to-end:
//   - service_endpoints + node_dns_state tables exist with the columns we rely on
//   - record_type / owner_kind CHECK constraints reject invalid values
//   - the (fqdn, record_type, target_ip) unique index rejects duplicates but
//     allows multi-A records (same fqdn+type, different IPs)
//   - node_dns_state.health CHECK constraint behaves
//   - FK on node_dns_state.node_id cascades on node delete
//   - FK on service_endpoints.node_id sets to NULL on node delete (records
//     for a removed node remain authoritative until the GC reconciles them)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_dns_service_endpoints_migration() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("⏭️  Skipping test_dns_service_endpoints_migration: external database in use");
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;
    Migrator::up(&db, None).await?;

    // ----- service_endpoints columns exist -----
    for col in [
        "id",
        "fqdn",
        "record_type",
        "target_ip",
        "target_port",
        "ttl",
        "owner_kind",
        "owner_id",
        "node_id",
        "generation",
        "created_at",
        "updated_at",
    ] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_name = 'service_endpoints' AND column_name = '{}')",
                    col
                ),
            ))
            .await?
            .expect("query returns one row");
        let exists: bool = row.try_get("", "exists")?;
        assert!(exists, "service_endpoints.{} must exist", col);
    }

    // ----- node_dns_state columns exist -----
    for col in ["node_id", "applied_generation", "last_sync_at", "health"] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_name = 'node_dns_state' AND column_name = '{}')",
                    col
                ),
            ))
            .await?
            .expect("query returns one row");
        let exists: bool = row.try_get("", "exists")?;
        assert!(exists, "node_dns_state.{} must exist", col);
    }

    // ----- valid A record inserts cleanly -----
    db.execute_unprepared(
        "INSERT INTO service_endpoints \
         (fqdn, record_type, target_ip, target_port, ttl, owner_kind, owner_id, generation) \
         VALUES \
            ('pg-orders-0.pg-orders.temps.local', 'A', '172.20.5.10', 5432, 5, 'service_member', 1, 1)",
    )
    .await?;

    // ----- multi-A allowed: same fqdn+type, different IP -----
    db.execute_unprepared(
        "INSERT INTO service_endpoints \
         (fqdn, record_type, target_ip, target_port, ttl, owner_kind, owner_id, generation) \
         VALUES \
            ('pg-orders.temps.local', 'A', '172.20.5.10', 5432, 5, 'service_role', 1, 2), \
            ('pg-orders.temps.local', 'A', '172.20.6.11', 5432, 5, 'service_role', 1, 2)",
    )
    .await?;

    // ----- duplicate (fqdn, record_type, target_ip) is rejected -----
    let dup = db
        .execute_unprepared(
            "INSERT INTO service_endpoints \
             (fqdn, record_type, target_ip, target_port, ttl, owner_kind, owner_id, generation) \
             VALUES \
                ('pg-orders.temps.local', 'A', '172.20.5.10', 5432, 5, 'service_role', 1, 3)",
        )
        .await;
    assert!(
        dup.is_err(),
        "duplicate (fqdn, record_type, target_ip) must be rejected, got {:?}",
        dup
    );

    // ----- AAAA accepted for v6 (cheap IPv6 readiness, ADR-011 §scope) -----
    db.execute_unprepared(
        "INSERT INTO service_endpoints \
         (fqdn, record_type, target_ip, target_port, ttl, owner_kind, owner_id, generation) \
         VALUES \
            ('pg-orders.temps.local', 'AAAA', 'fd00::5:10', 5432, 5, 'service_role', 1, 4)",
    )
    .await?;

    // ----- record_type CHECK rejects unknown values -----
    let bad_type = db
        .execute_unprepared(
            "INSERT INTO service_endpoints \
             (fqdn, record_type, target_ip, ttl, owner_kind, owner_id, generation) \
             VALUES ('x.temps.local', 'TXT', '1.2.3.4', 30, 'static', 1, 5)",
        )
        .await;
    assert!(
        bad_type.is_err(),
        "record_type must be one of (A, AAAA, SRV, CNAME), got {:?}",
        bad_type
    );

    // ----- owner_kind CHECK rejects unknown values -----
    let bad_owner = db
        .execute_unprepared(
            "INSERT INTO service_endpoints \
             (fqdn, record_type, target_ip, ttl, owner_kind, owner_id, generation) \
             VALUES ('y.temps.local', 'A', '1.2.3.4', 30, 'whatever', 1, 6)",
        )
        .await;
    assert!(
        bad_owner.is_err(),
        "owner_kind must be one of \
         (service_member, service_role, node, static), got {:?}",
        bad_owner
    );

    // ----- node_dns_state.health CHECK rejects unknown values -----
    // First insert a node we can reference.
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
         labels, capacity) \
         VALUES ('worker-1', 'h1', '127.0.0.1', '10.0.0.1', 'worker', 'active', '{}', '{}')",
    )
    .await?;
    let node_id_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM nodes WHERE name = 'worker-1'".to_string(),
        ))
        .await?
        .expect("node row");
    let node_id: i32 = node_id_row.try_get("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO node_dns_state (node_id, applied_generation, health) \
         VALUES ({node_id}, 0, 'healthy')"
    ))
    .await?;

    let bad_health = db
        .execute_unprepared(&format!(
            "UPDATE node_dns_state SET health = 'on-fire' WHERE node_id = {node_id}"
        ))
        .await;
    assert!(
        bad_health.is_err(),
        "health must be one of (healthy, degraded, stale, unknown), got {:?}",
        bad_health
    );

    // ----- valid health update succeeds -----
    db.execute_unprepared(&format!(
        "UPDATE node_dns_state SET health = 'degraded' WHERE node_id = {node_id}"
    ))
    .await?;

    // ----- FK cascade: deleting the node deletes node_dns_state row -----
    db.execute_unprepared(&format!("DELETE FROM nodes WHERE id = {node_id}"))
        .await?;
    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT COUNT(*)::int AS c FROM node_dns_state WHERE node_id = {node_id}"),
        ))
        .await?
        .expect("count row");
    let count: i32 = remaining.try_get("", "c")?;
    assert_eq!(
        count, 0,
        "node_dns_state row should cascade-delete with its node"
    );

    // ----- dns_generation singleton: seeded with current=0, then bumped on
    // purpose by each migration listed in DNS_GENERATION_BUMPS:
    // - m20261022_000001_dns_name_claims rewrites record owners, so
    //   resolvers must re-read the zone;
    // - m20261205_000001_refresh_worker_dns_for_scoped_names makes every
    //   worker refresh its internal names once on upgrade.
    // A new migration that bumps the generation adds itself to the list. -----
    const DNS_GENERATION_BUMPS: &[&str] = &[
        "m20261022_000001_dns_name_claims",
        "m20261205_000001_refresh_worker_dns_for_scoped_names",
    ];
    let g_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, current FROM dns_generation".to_string(),
        ))
        .await?
        .expect("dns_generation singleton row");
    let g_id: i32 = g_row.try_get("", "id")?;
    let g_current: i64 = g_row.try_get("", "current")?;
    assert_eq!(g_id, 1);
    assert_eq!(
        g_current,
        DNS_GENERATION_BUMPS.len() as i64,
        "dns_generation is seeded at 0 and bumped once by each of {DNS_GENERATION_BUMPS:?}"
    );

    // ----- dns_generation singleton CHECK rejects id != 1 -----
    let bad_id = db
        .execute_unprepared("INSERT INTO dns_generation (id, current) VALUES (2, 0)")
        .await;
    assert!(
        bad_id.is_err(),
        "dns_generation must be a singleton (id = 1), got {:?}",
        bad_id
    );

    // ----- m20260427_000003: service_members.compute_ip column exists -----
    let compute_ip_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'service_members' AND column_name = 'compute_ip') AS exists"
                .to_string(),
        ))
        .await?
        .expect("query returns one row");
    let exists: bool = compute_ip_row.try_get("", "exists")?;
    assert!(exists, "service_members.compute_ip must exist");

    println!("✅ dns service-endpoints migration verified");
    Ok(())
}

// ---------------------------------------------------------------------------
// Regression test: m20260705_000001_add_visitor_unique_index must repoint ALL
// visitor FK tables before deleting duplicates.
//
// The original migration only handled proxy_logs and request_sessions.  The
// six missing tables were:
//   - session_replay_sessions (CASCADE delete — the critical one: the old code
//     would silently CASCADE-DELETE recording rows instead of repointing them)
//   - performance_metrics, request_logs, events, error_groups, error_events
//     (SetNull — the old code would null out visitor associations that still
//     had a live canonical row to point to)
//
// This test reproduces the CASCADE data-loss scenario by:
//   1. Running every migration up to but not including the target.
//   2. Inserting two visitor rows with the same (visitor_id, project_id).
//      The row with the HIGHER serial id is the "duplicate"; the one with
//      the LOWER id is the "canonical".
//   3. Inserting a session_replay_sessions row whose visitor_id points at
//      the DUPLICATE row (so the old code would have cascade-deleted it).
//   4. Running the target migration.
//   5. Asserting the session_replay_sessions row still exists and now
//      points at the CANONICAL visitor id.
//   6. Asserting the duplicate visitor row is gone and the unique index
//      was created.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_visitor_dedup_migration_repoints_session_replay_sessions() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_visitor_dedup_migration_repoints_session_replay_sessions: \
             external database in use"
        );
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);

    let db = connect_with_retries(&db_url).await?;

    // ── 1. Apply every migration up to but not including the target. ──────
    let target = "m20260705_000001_add_visitor_unique_index";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {} not found in Migrator", target));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    // Sanity: the target should not be applied yet.
    let pre_state = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT EXISTS (SELECT 1 FROM seaql_migrations WHERE version = '{}') AS applied",
                target
            ),
        ))
        .await?
        .expect("query returns one row");
    let applied: bool = pre_state.try_get("", "applied")?;
    assert!(
        !applied,
        "target migration {} must not be applied before the test body runs",
        target
    );

    // ── 2. Insert minimal prerequisite rows. ─────────────────────────────
    // project
    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('test-proj', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'test-proj-slug')",
    )
    .await?;
    let proj_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM projects WHERE slug = 'test-proj-slug'".to_string(),
        ))
        .await?
        .expect("project row");
    let proj_id: i32 = proj_row.try_get("", "id")?;

    // environment
    db.execute_unprepared(&format!(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, \
         created_at, updated_at, project_id) \
         VALUES ('production', 'prod', 'prod', 'prod.example.test', '[]', \
                 now(), now(), {proj_id})"
    ))
    .await?;
    let env_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT id FROM environments WHERE project_id = {proj_id}"),
        ))
        .await?
        .expect("environment row");
    let env_id: i32 = env_row.try_get("", "id")?;

    // deployment
    db.execute_unprepared(&format!(
        "INSERT INTO deployments (project_id, environment_id, created_at, updated_at, \
         slug, state, metadata) \
         VALUES ({proj_id}, {env_id}, now(), now(), 'deploy-1', 'ready', '{{}}'::json)"
    ))
    .await?;
    let dep_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT id FROM deployments WHERE project_id = {proj_id}"),
        ))
        .await?
        .expect("deployment row");
    let dep_id: i32 = dep_row.try_get("", "id")?;

    // ── 3. Insert two visitor rows with the same (visitor_id, project_id). ─
    // The first INSERT gets the lower serial id → that is the canonical row.
    // The second INSERT gets the higher serial id → that is the duplicate.
    let shared_visitor_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    db.execute_unprepared(&format!(
        "INSERT INTO visitor (visitor_id, first_seen, last_seen, project_id, environment_id) \
         VALUES ('{shared_visitor_uuid}', now(), now(), {proj_id}, {env_id})"
    ))
    .await?;
    let canonical_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT id FROM visitor WHERE visitor_id = '{shared_visitor_uuid}' \
                 ORDER BY id ASC LIMIT 1"
            ),
        ))
        .await?
        .expect("canonical visitor row");
    let canonical_id: i32 = canonical_row.try_get("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO visitor (visitor_id, first_seen, last_seen, project_id, environment_id) \
         VALUES ('{shared_visitor_uuid}', now(), now(), {proj_id}, {env_id})"
    ))
    .await?;
    let duplicate_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT id FROM visitor WHERE visitor_id = '{shared_visitor_uuid}' \
                 ORDER BY id DESC LIMIT 1"
            ),
        ))
        .await?
        .expect("duplicate visitor row");
    let duplicate_id: i32 = duplicate_row.try_get("", "id")?;

    assert!(
        canonical_id < duplicate_id,
        "test setup error: canonical id ({}) must be < duplicate id ({})",
        canonical_id,
        duplicate_id
    );

    // ── 4. Insert a session_replay_sessions row pointing at the DUPLICATE. ─
    // With the unfixed migration this row would be CASCADE-DELETED when the
    // duplicate visitor row is deleted.
    db.execute_unprepared(&format!(
        "INSERT INTO session_replay_sessions \
         (session_replay_id, visitor_id, project_id, environment_id, deployment_id) \
         VALUES ('replay-001', {duplicate_id}, {proj_id}, {env_id}, {dep_id})"
    ))
    .await?;

    // ── 5. Apply the target migration. ───────────────────────────────────
    Migrator::up(&db, None).await?;

    // ── 6. The session_replay_sessions row must STILL EXIST. ─────────────
    let srs_count_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS c FROM session_replay_sessions \
             WHERE session_replay_id = 'replay-001'"
                .to_string(),
        ))
        .await?
        .expect("count row");
    let srs_count: i32 = srs_count_row.try_get("", "c")?;
    assert_eq!(
        srs_count, 1,
        "session_replay_sessions row must survive the migration — \
         CASCADE-DELETE via duplicate visitor deletion is the bug being fixed"
    );

    // ── 7. Its visitor_id must now point at the CANONICAL row. ───────────
    let srs_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT visitor_id FROM session_replay_sessions \
             WHERE session_replay_id = 'replay-001'"
                .to_string(),
        ))
        .await?
        .expect("session_replay_sessions row");
    let repointed_visitor_id: i32 = srs_row.try_get("", "visitor_id")?;
    assert_eq!(
        repointed_visitor_id, canonical_id,
        "session_replay_sessions.visitor_id must be repointed from \
         duplicate ({}) to canonical ({}), got {}",
        duplicate_id, canonical_id, repointed_visitor_id
    );

    // ── 8. The duplicate visitor row must be gone; canonical must remain. ─
    let visitor_count_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT count(*)::int AS c FROM visitor \
                 WHERE visitor_id = '{shared_visitor_uuid}'"
            ),
        ))
        .await?
        .expect("visitor count row");
    let visitor_count: i32 = visitor_count_row.try_get("", "c")?;
    assert_eq!(
        visitor_count, 1,
        "exactly one visitor row must remain after deduplication (got {})",
        visitor_count
    );

    let remaining_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT id FROM visitor WHERE visitor_id = '{shared_visitor_uuid}'"),
        ))
        .await?
        .expect("remaining visitor row");
    let remaining_id: i32 = remaining_row.try_get("", "id")?;
    assert_eq!(
        remaining_id, canonical_id,
        "the remaining visitor row must be the canonical (lowest-id) one"
    );

    // ── 9. The unique index must exist. ───────────────────────────────────
    let idx_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_indexes \
             WHERE indexname = 'visitor_visitor_id_project_id_key') AS present"
                .to_string(),
        ))
        .await?
        .expect("index query");
    let idx_present: bool = idx_row.try_get("", "present")?;
    assert!(
        idx_present,
        "visitor_visitor_id_project_id_key unique index must exist after migration"
    );

    println!(
        "✅ visitor dedup migration correctly repointed session_replay_sessions \
         from duplicate visitor {} to canonical visitor {} and created unique index",
        duplicate_id, canonical_id
    );
    Ok(())
}

/// Number of connection attempts made by [`connect_with_retries`].
///
/// [`postgres_ready_wait_for`] is what actually removes the startup race; this
/// retry is only a backstop for the brief window between the server logging
/// "ready to accept connections" and the listener accepting on the mapped
/// port. It is deliberately generous because the cost is paid only when the
/// database is genuinely unreachable — the happy path returns on attempt 1.
const DB_CONNECT_ATTEMPTS: u32 = 15;
const DB_CONNECT_RETRY_DELAY: tokio::time::Duration = tokio::time::Duration::from_secs(2);

async fn connect_with_retries(db_url: &str) -> anyhow::Result<DatabaseConnection> {
    let mut last_err = None;
    for attempt in 1..=DB_CONNECT_ATTEMPTS {
        match Database::connect(db_url).await {
            Ok(db) => return Ok(db),
            Err(e) => {
                println!(
                    "Database connection attempt {attempt}/{DB_CONNECT_ATTEMPTS} failed ({e}), \
                     retrying in {}s...",
                    DB_CONNECT_RETRY_DELAY.as_secs()
                );
                last_err = Some(e);
                tokio::time::sleep(DB_CONNECT_RETRY_DELAY).await;
            }
        }
    }
    Err(anyhow::anyhow!(
        "Failed to connect to database after {DB_CONNECT_ATTEMPTS} attempts: {}",
        last_err.expect("at least one attempt was made")
    ))
}

// ---------------------------------------------------------------------------
// Regression test: m20260502_000001_add_observe_correlation must succeed even
// when proxy_logs has compressed chunks.
//
// The v1 of that migration ran plain `ALTER TABLE … ADD COLUMN` against
// `proxy_logs`, which on prod-style installs is a TimescaleDB hypertable with
// a 7-day compression policy from `m20260225_000001_add_proxy_logs_retention`.
// Once a chunk compresses, the ALTER fails with `chunk not found` and leaves
// the schema half-applied — observed in production with no clean way forward
// short of manual SQL recovery.
//
// Local dev never caught it because local DBs typically have no rows older
// than 7 days, so no chunk has compressed yet. This test reproduces the
// failure mode by forcing compression on a backfilled chunk before running
// the migrator.
//
// The current migration removes the policy, decompresses every chunk, runs
// the ALTERs, then restores the policy. This test pins that contract.
#[tokio::test]
async fn test_observe_correlation_migration_handles_compressed_proxy_logs() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_observe_correlation_migration_handles_compressed_proxy_logs: \
             external database in use"
        );
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);
    let db = connect_with_retries(&db_url).await?;

    // ── 1. Apply every migration EXCEPT our target so we land on the same
    //       schema state prod was in just before the v1 migration ran. ──────
    let target = "m20260502_000001_add_observe_correlation";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {} not found in Migrator", target));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    // Sanity: target migration should NOT be applied yet.
    let pre_state = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT EXISTS (SELECT 1 FROM seaql_migrations WHERE version = '{}') AS applied",
                target
            ),
        ))
        .await?
        .expect("query returns one row");
    let applied: bool = pre_state.try_get("", "applied")?;
    assert!(
        !applied,
        "target migration {} should not be applied yet — adjust pre-target count",
        target
    );

    // ── 2. Backfill proxy_logs with rows older than the 7-day compression
    //       window so the resulting chunks are eligible for compression.
    //       The schema needs to match what `m20250101_000001_initial_schema`
    //       defined; we only set the columns required by the NOT NULL
    //       constraints and let the rest default. ──────────────────────────
    db.execute_unprepared(
        "INSERT INTO proxy_logs ( \
             timestamp, method, path, host, status_code, request_source, \
             is_system_request, routing_status, request_id, created_date \
         ) \
         SELECT \
             now() - INTERVAL '10 days' - (s * INTERVAL '1 minute'), \
             'GET', '/api/old/' || s, 'example.test', 200, 'proxy', \
             false, 'routed', 'req-' || s, \
             (now() - INTERVAL '10 days' - (s * INTERVAL '1 minute'))::date \
         FROM generate_series(1, 30) s",
    )
    .await?;

    // ── 3. Force compression on every chunk that's eligible. This mimics
    //       what TimescaleDB's background compression worker does on prod
    //       when chunks age past the 7-day window. ──────────────────────────
    db.execute_unprepared(
        "SELECT compress_chunk(c, if_not_compressed => TRUE) \
         FROM show_chunks('proxy_logs', older_than => now() - INTERVAL '7 days') c",
    )
    .await?;

    let pre = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) FILTER (WHERE is_compressed) AS compressed, count(*) AS total \
             FROM timescaledb_information.chunks WHERE hypertable_name = 'proxy_logs'"
                .to_string(),
        ))
        .await?
        .expect("chunk count");
    let compressed_before: i64 = pre.try_get("", "compressed")?;
    let total_before: i64 = pre.try_get("", "total")?;
    assert!(
        compressed_before > 0,
        "test setup must produce at least one compressed chunk \
         (got {} compressed / {} total) — \
         without that the regression isn't reproducible",
        compressed_before,
        total_before
    );

    // ── 4. Apply the target migration. With v1 this would have errored on
    //       the second ALTER; with the current code it must succeed. ───────
    Migrator::up(&db, None).await?;

    // ── 5. Verify the schema landed correctly. ─────────────────────────────
    for (table, col) in [
        ("proxy_logs", "trace_id"),
        ("proxy_logs", "error_group_id"),
        ("revenue_events", "deployment_id"),
        ("revenue_events", "environment_id"),
        ("revenue_events", "trace_id"),
        ("error_events", "trace_id_indexed"),
    ] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_name = '{}' AND column_name = '{}') AS present",
                    table, col
                ),
            ))
            .await?
            .expect("col query returns one row");
        let present: bool = row.try_get("", "present")?;
        assert!(present, "{}.{} must exist after migration", table, col);
    }

    for index in [
        "idx_proxy_logs_project_trace",
        "idx_proxy_logs_error_group",
        "idx_revenue_events_project_occurred",
        "idx_error_events_project_trace",
    ] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE indexname = '{}') AS present",
                    index
                ),
            ))
            .await?
            .expect("index query returns one row");
        let present: bool = row.try_get("", "present")?;
        assert!(present, "index {} must exist after migration", index);
    }

    // ── 6. The current migration relies on hypertable-atomic
    //       `ADD COLUMN IF NOT EXISTS` instead of the old per-chunk
    //       decompress dance (see m20260502's header for why that was
    //       abandoned after the orphan-chunk incident). Pin that contract:
    //       compressed chunks must have survived the migration untouched —
    //       if this ever starts decompressing again, that's a regression
    //       back toward the v1 approach and needs a deliberate decision.
    let post = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) FILTER (WHERE is_compressed) AS compressed \
             FROM timescaledb_information.chunks WHERE hypertable_name = 'proxy_logs'"
                .to_string(),
        ))
        .await?
        .expect("post chunk count");
    let compressed_after: i64 = post.try_get("", "compressed")?;
    assert!(
        compressed_after > 0,
        "expected compressed proxy_logs chunks to survive the migration \
         (the ALTER path must not decompress); got {} compressed after, {} before",
        compressed_after,
        compressed_before
    );

    // ── 7. Compression policy must be restored. ────────────────────────────
    let policy_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM timescaledb_information.jobs \
             WHERE hypertable_name = 'proxy_logs' AND application_name LIKE 'Columnstore%'"
                .to_string(),
        ))
        .await?
        .expect("policy count");
    let policy_count: i64 = policy_row.try_get("", "n")?;
    assert_eq!(
        policy_count, 1,
        "compression policy must be re-added after migration (got {})",
        policy_count
    );

    // ── 8. Data must be intact. ────────────────────────────────────────────
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM proxy_logs".to_string(),
        ))
        .await?
        .expect("row count");
    let row_count: i64 = row.try_get("", "n")?;
    assert_eq!(
        row_count, 30,
        "all 30 backfilled rows must survive the decompress-alter-recompress cycle"
    );

    println!(
        "✅ observe correlation migration succeeded with {} compressed chunks before",
        compressed_before
    );
    Ok(())
}

/// Idempotency guard: re-running the observe correlation migration on an
/// already-migrated DB must succeed silently. Catches regressions where
/// someone replaces an `IF NOT EXISTS` with a plain ALTER.
#[tokio::test]
async fn test_observe_correlation_migration_is_idempotent() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_observe_correlation_migration_is_idempotent: \
             external database in use"
        );
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);
    let db = connect_with_retries(&db_url).await?;

    Migrator::up(&db, None).await?;

    // Strip the recorded migration row so Sea-ORM thinks it needs to run
    // again; the migration body itself must still be a no-op.
    db.execute_unprepared(
        "DELETE FROM seaql_migrations WHERE version = 'm20260502_000001_add_observe_correlation'",
    )
    .await?;

    // Should succeed without error — every step uses IF NOT EXISTS / if_exists.
    Migrator::up(&db, None).await?;

    println!("✅ observe correlation migration is idempotent");
    Ok(())
}

// ---------------------------------------------------------------------------
// Reproduction: the actual prod failure. The original "chunk not found" error
// comes from a race between two concurrent operations on the same hypertable
// — typically the migration's `decompress_chunk(c)` enumerated via
// `show_chunks()` racing with the background retention worker that drops
// chunks older than 30 days. By the time `decompress_chunk(stale_oid)`
// runs, the chunk has already been dropped, and TimescaleDB throws.
//
// This test reconstructs the race deterministically by running retention in
// a tight loop in a background tokio task while the migration executes in
// the foreground. The fixed migration must complete cleanly even though
// retention is constantly mutating chunk metadata.
//
// To verify this test catches the regression, replace the v4 migration's
// `alter_job(scheduled => false)` with a no-op — the test must then fail.
#[tokio::test]
async fn test_observe_correlation_migration_survives_concurrent_retention() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_observe_correlation_migration_survives_concurrent_retention: \
             external database in use"
        );
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{}/postgres", port);
    let db = connect_with_retries(&db_url).await?;

    // Bring schema up to but not including the target migration.
    let target = "m20260502_000001_add_observe_correlation";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {} not found in Migrator", target));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    // Backfill `proxy_logs` with rows spanning 1d → 35d so retention can
    // actually drop something on each run, AND so we have plenty of
    // compressed chunks the migration must decompress.
    db.execute_unprepared(
        "INSERT INTO proxy_logs ( \
             timestamp, method, path, host, status_code, request_source, \
             is_system_request, routing_status, request_id, created_date \
         ) \
         SELECT \
             now() - (s * INTERVAL '1 day') - (i * INTERVAL '1 hour'), \
             'GET', '/api/r/' || s || '/' || i, 'example.test', 200, 'proxy', \
             false, 'routed', 'r-' || s || '-' || i, \
             (now() - (s * INTERVAL '1 day') - (i * INTERVAL '1 hour'))::date \
         FROM generate_series(1, 35) s, generate_series(1, 4) i",
    )
    .await?;
    db.execute_unprepared(
        "SELECT compress_chunk(c, if_not_compressed => TRUE) \
         FROM show_chunks('proxy_logs', older_than => now() - INTERVAL '7 days') c",
    )
    .await?;

    let pre = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) FILTER (WHERE is_compressed) AS compressed, count(*) AS total \
             FROM timescaledb_information.chunks WHERE hypertable_name = 'proxy_logs'"
                .to_string(),
        ))
        .await?
        .expect("chunk count");
    let compressed_before: i64 = pre.try_get("", "compressed")?;
    let total_before: i64 = pre.try_get("", "total")?;
    assert!(
        compressed_before > 0 && total_before > 5,
        "test setup must produce both compressed and uncompressed chunks \
         (got {} compressed / {} total) — race surface is too small otherwise",
        compressed_before,
        total_before
    );

    // Spawn a background task that hammers retention. We need a separate
    // connection because the main connection will hold an exclusive lock
    // on `proxy_logs` while the migration runs. The retention CALL will
    // block on that lock — exactly what we want.
    let bg_url = db_url.clone();
    let bg_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let bg_stop_clone = bg_stop.clone();
    let bg_handle = tokio::spawn(async move {
        let bg_db = sea_orm::Database::connect(&bg_url).await?;
        // Find the retention job id once.
        let row = bg_db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT job_id FROM timescaledb_information.jobs \
                 WHERE hypertable_name = 'proxy_logs' \
                   AND proc_name = 'policy_retention' LIMIT 1"
                    .to_string(),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("retention job not found"))?;
        let job_id: i32 = row.try_get("", "job_id")?;
        let call_sql = format!("CALL run_job({})", job_id);

        while !bg_stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
            // We don't care about the result — the worker may legitimately
            // fail when the migration has it locked or when the job_id was
            // briefly removed during alter_job. We're only here to maximize
            // the chance of a race.
            let _ = bg_db.execute_unprepared(&call_sql).await;
            tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
        }
        Ok::<(), anyhow::Error>(())
    });

    // Now run the migration. Must succeed despite the retention worker
    // hammering the same hypertable.
    let migration_result = Migrator::up(&db, None).await;

    // Stop and join the retention thrasher.
    bg_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = bg_handle.await;

    migration_result?;

    // Schema must be intact post-race.
    for (table, col) in [
        ("proxy_logs", "trace_id"),
        ("proxy_logs", "error_group_id"),
        ("revenue_events", "deployment_id"),
        ("error_events", "trace_id_indexed"),
    ] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_name = '{}' AND column_name = '{}') AS present",
                    table, col
                ),
            ))
            .await?
            .expect("col query returns one row");
        let present: bool = row.try_get("", "present")?;
        assert!(present, "{}.{} must exist after migration", table, col);
    }

    // Background jobs must be re-enabled — the migration paused them and
    // forgetting to restore would silently disable compression / retention
    // on prod.
    let jobs_row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) FILTER (WHERE scheduled) AS active, count(*) AS total \
             FROM timescaledb_information.jobs WHERE hypertable_name = 'proxy_logs'"
                .to_string(),
        ))
        .await?
        .expect("jobs query");
    let active: i64 = jobs_row.try_get("", "active")?;
    let total_jobs: i64 = jobs_row.try_get("", "total")?;
    assert_eq!(
        active, total_jobs,
        "every TimescaleDB job that was active before the migration must be \
         active after (got {} active / {} total)",
        active, total_jobs
    );

    println!(
        "✅ migration survived concurrent retention (started with {} compressed / {} total chunks)",
        compressed_before, total_before
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Regression test: the MFA session-purpose migration must fail closed.
// Pre-upgrade rows are ambiguous, so all are revoked. An old binary may still
// omit `mfa_pending` during a rolling upgrade; the database default must mark
// such rows pending rather than authenticate them.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_mfa_pending_migration_revokes_ambiguous_sessions_and_defaults_closed(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("⏭️  Skipping MFA session migration test: external database in use");
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        // Same fix as TestDatabase (#196) and CI's shared container: the
        // TimescaleDB background-worker launcher polls independently of the
        // test and can compress/drop chunks mid-test ("chunk not found").
        // Disabling background workers kills that scheduler race; tests
        // that deliberately race jobs (concurrent-retention) still work,
        // because `CALL run_job(...)` executes in-session, not via the
        // launcher.
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            println!("⏭️  Skipping MFA session migration test: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20260713_000001_add_mfa_pending_to_sessions";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    let user = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO users (name, email, created_at, updated_at) \
             VALUES ('MFA migration user', 'mfa-migration@example.test', now(), now()) \
             RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted user row");
    let user_id: i32 = user.try_get("", "id")?;

    db.execute_unprepared(&format!(
        "INSERT INTO sessions (user_id, session_token, expires_at) VALUES \
         ({user_id}, 'pre-upgrade-real', now() + INTERVAL '7 days'), \
         ({user_id}, 'pre-upgrade-challenge', now() + INTERVAL '5 minutes')"
    ))
    .await?;

    Migrator::up(&db, None).await?;

    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM sessions".to_string(),
        ))
        .await?
        .expect("session count row");
    let remaining_count: i32 = remaining.try_get("", "count")?;
    assert_eq!(
        remaining_count, 0,
        "all ambiguous pre-upgrade sessions must be revoked"
    );

    let column = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_nullable, column_default \
             FROM information_schema.columns \
             WHERE table_schema = current_schema() \
               AND table_name = 'sessions' \
               AND column_name = 'mfa_pending'"
                .to_string(),
        ))
        .await?
        .expect("mfa_pending schema row");
    let is_nullable: String = column.try_get("", "is_nullable")?;
    let column_default: String = column.try_get("", "column_default")?;
    assert_eq!(is_nullable, "NO", "mfa_pending must remain mandatory");
    assert_eq!(
        column_default, "true",
        "omitted session purpose must default to MFA-pending"
    );

    let legacy_insert = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "INSERT INTO sessions (user_id, session_token, expires_at) \
                 VALUES ({user_id}, 'mixed-version-challenge', now() + INTERVAL '5 minutes') \
                 RETURNING mfa_pending"
            ),
        ))
        .await?
        .expect("legacy-style session insert");
    let defaults_pending: bool = legacy_insert.try_get("", "mfa_pending")?;
    assert!(
        defaults_pending,
        "a mixed-version insert that omits purpose must fail closed"
    );

    db.execute_unprepared(&format!(
        "INSERT INTO sessions (user_id, session_token, expires_at, mfa_pending) \
         VALUES ({user_id}, 'new-real-session', now() + INTERVAL '7 days', FALSE)"
    ))
    .await?;

    Ok(())
}

/// The feature-flag migration must be reversible: `down` drops the child table
/// before the parent, and a re-`up` must rebuild the exact schema.
///
/// Worth a dedicated test because the two tables are linked by a foreign key,
/// so dropping them in the wrong order fails, and because a half-applied
/// rollback would leave an operator unable to migrate forward again.
#[tokio::test]
async fn test_feature_flags_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping feature-flag migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };

    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    Migrator::up(&db, None).await?;
    assert_eq!(
        feature_flag_table_count(&db).await?,
        2,
        "both feature-flag tables must exist after `up`"
    );

    // Roll back exactly through the feature-flag migration in registry order.
    // Older-named migrations may be appended later to preserve upgrade order.
    let target = "m20260802_000002_create_feature_flags";
    roll_back_through(&db, target).await?;
    assert_eq!(
        feature_flag_table_count(&db).await?,
        0,
        "`down` must drop both tables, child before parent"
    );

    // Forward again: an operator who rolled back must be able to upgrade.
    Migrator::up(&db, None).await?;
    assert_eq!(
        feature_flag_table_count(&db).await?,
        2,
        "re-running `up` after a rollback must rebuild both tables"
    );

    // `last_evaluated_at` belongs on `feature_flags` (the row always exists and
    // the question is per-flag), NOT on `feature_flag_environments`. Assert
    // both directions: a positive check so the follow-up migration cannot be
    // silently dropped from `mod.rs` and still pass, and a negative one so it
    // does not drift back onto the environments table.
    let placement = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT \
                (SELECT count(*)::int FROM information_schema.columns \
                  WHERE table_name = 'feature_flags' \
                    AND column_name = 'last_evaluated_at') AS on_flags, \
                (SELECT count(*)::int FROM information_schema.columns \
                  WHERE table_name = 'feature_flag_environments' \
                    AND column_name = 'last_evaluated_at') AS on_environments"
                .to_string(),
        ))
        .await?
        .expect("column placement");
    let on_flags: i32 = placement.try_get("", "on_flags")?;
    let on_environments: i32 = placement.try_get("", "on_environments")?;
    assert_eq!(
        on_flags, 1,
        "feature_flags.last_evaluated_at must exist — is m20260803_000001 registered?"
    );
    assert_eq!(
        on_environments, 0,
        "last_evaluated_at must not be on feature_flag_environments"
    );

    Ok(())
}

async fn feature_flag_table_count(db: &DatabaseConnection) -> anyhow::Result<i32> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS n FROM information_schema.tables \
             WHERE table_schema = 'public' \
               AND table_name IN ('feature_flags', 'feature_flag_environments')"
                .to_string(),
        ))
        .await?
        .expect("table count");
    Ok(row.try_get("", "n")?)
}

/// A normal forward migration must include the latest security-relevant
/// ownership and AI catalog schema.
#[tokio::test]
async fn test_api_traffic_ai_and_model_catalog_migrations() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping AI catalog migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };

    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;
    Migrator::up(&db, None).await?;

    let schema = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT \
                EXISTS (SELECT 1 FROM information_schema.columns \
                  WHERE table_schema = 'public' AND table_name = 'projects' \
                    AND column_name = 'ai_api_traffic_summary_enabled') AS consent_column, \
                EXISTS (SELECT 1 FROM information_schema.tables \
                  WHERE table_schema = 'public' AND table_name = 'ai_provider_models') AS model_table, \
                EXISTS (SELECT 1 FROM pg_constraint \
                  WHERE conname = 'fk_ai_provider_models_key') AS model_key_fk, \
                (SELECT COUNT(*)::int FROM information_schema.columns \
                  WHERE table_schema = 'public' AND table_name = 'ai_gateway_config' \
                    AND column_name IN ('summary_provider_id', 'summary_model', \
                                        'summary_thinking_level')) AS summary_columns, \
                EXISTS (SELECT 1 FROM information_schema.columns \
                  WHERE table_schema = 'public' AND table_name = 'external_services' \
                    AND column_name = 'created_by_user_id') AS service_creator_column, \
                EXISTS (SELECT 1 FROM pg_constraint \
                  WHERE conname = 'fk_external_services_created_by_user') AS service_creator_fk"
                .to_string(),
        ))
        .await?
        .expect("migration schema query");
    assert!(schema.try_get::<bool>("", "consent_column")?);
    assert!(schema.try_get::<bool>("", "model_table")?);
    assert!(schema.try_get::<bool>("", "model_key_fk")?);
    assert_eq!(schema.try_get::<i32>("", "summary_columns")?, 3);
    assert!(schema.try_get::<bool>("", "service_creator_column")?);
    assert!(schema.try_get::<bool>("", "service_creator_fk")?);

    // Exercise the creator-ownership migration's reversal and re-application so
    // upgrades retain an emergency rollback.
    //
    // How far down to go is *derived* rather than hardcoded to 1. It used to
    // assume this was the newest migration, which silently stopped being true
    // the moment anything was appended after it — and then failed by rolling
    // back an unrelated migration and asserting about a column that migration
    // never touched, which reads as "the creator migration is broken".
    let steps = steps_back_to(MIGRATION_EXTERNAL_SERVICE_CREATOR);
    Migrator::down(&db, Some(steps)).await?;
    let creator_column_after_down = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
               WHERE table_schema = 'public' AND table_name = 'external_services' \
                 AND column_name = 'created_by_user_id') AS present"
                .to_string(),
        ))
        .await?
        .expect("creator column rollback query");
    assert!(!creator_column_after_down.try_get::<bool>("", "present")?);

    Migrator::up(&db, Some(steps)).await?;
    let creator_column_after_reapply = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
               WHERE table_schema = 'public' AND table_name = 'external_services' \
                 AND column_name = 'created_by_user_id') AS present"
                .to_string(),
        ))
        .await?
        .expect("creator column reapply query");
    assert!(creator_column_after_reapply.try_get::<bool>("", "present")?);

    Ok(())
}

/// The AI workspace feature is a seven-migration chain whose later steps
/// depend on columns, constraints, and indexes installed by earlier steps.
/// Exercise the chain as PostgreSQL actually sees it, including rollback and
/// re-application, instead of relying only on MockDatabase SQL-shape tests.
#[tokio::test]
async fn test_ai_workspace_migration_chain_up_down_and_reapply() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping AI workspace migration-chain test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping AI workspace migration-chain test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let chain = [
        "m20260831_000001_ai_first_applications",
        "m20260901_000001_persist_ai_turn_state",
        "m20260901_000002_user_owned_ai_conversations",
        "m20260903_000001_application_workspace_topology",
        "m20260903_000002_harden_application_workspaces",
        "m20260903_000003_application_workspace_quarantine",
        "m20260903_000004_repair_application_primary_projects",
    ];
    let migrations = Migrator::migrations();
    let first = migrations
        .iter()
        .position(|migration| migration.name() == chain[0])
        .expect("first AI workspace migration is registered");
    let registered = migrations[first..first + chain.len()]
        .iter()
        .map(|migration| migration.name().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        registered,
        chain
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>()
    );

    Migrator::up(&db, Some(first as u32)).await?;
    let user = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO users (name, email, created_at, updated_at) \
             VALUES ('AI migration user', 'ai-workspace-migration@example.test', now(), now()) \
             RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted AI migration user");
    let user_id: i32 = user.try_get("", "id")?;
    let project = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug) \
             VALUES ('AI migration project', '', '', '.', 'main', 'nodejs', now(), now(), \
                     'ai-workspace-migration') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted AI migration project");
    let project_id: i32 = project.try_get("", "id")?;

    // Seed rows between the first migration and the topology migrations so
    // the real database exercises the legacy data backfills, not only the
    // final empty-schema shape.
    Migrator::up(&db, Some(1)).await?;
    let application = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "INSERT INTO ai_applications (public_id, name, created_by) \
                 VALUES ('app_migration', 'Migration app', {user_id}) RETURNING id"
            ),
        ))
        .await?
        .expect("inserted legacy application");
    let application_id: i64 = application.try_get("", "id")?;
    db.execute_unprepared(&format!(
        "INSERT INTO ai_application_projects (application_id, project_id) \
         VALUES ({application_id}, {project_id}); \
         INSERT INTO ai_conversations \
           (public_id, project_id, application_id, context_type, context_id, created_by) \
         VALUES ('conversation_migration', {project_id}, {application_id}, \
                 'application', 'app_migration', {user_id});"
    ))
    .await?;
    // Advance through the topology migration, then prove the hardening step
    // refuses incompatible production data transactionally. This sequence is
    // intentionally separate from the later migrations: applying the whole
    // remainder at once only exercises safe topology defaults.
    Migrator::up(&db, Some(3)).await?;
    db.execute_unprepared(&format!(
        "UPDATE ai_application_workspaces \
         SET runtime = 'custom', image = 'registry.example/custom:latest', \
             cpu_limit = 12 \
         WHERE application_id = {application_id}"
    ))
    .await?;
    let hardening_refusal = Migrator::up(&db, Some(1))
        .await
        .expect_err("hardening must refuse incompatible workspace settings");
    assert!(
        hardening_refusal
            .to_string()
            .contains("cannot harden application workspaces"),
        "hardening refusal must tell the operator what to repair: {hardening_refusal}"
    );
    let refused_state = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT runtime, image, cpu_limit, \
                   NOT EXISTS (SELECT 1 FROM seaql_migrations \
                     WHERE version = '{}') AS migration_unapplied \
                 FROM ai_application_workspaces WHERE application_id = {application_id}",
                chain[4]
            ),
        ))
        .await?
        .expect("workspace survives refused hardening");
    assert_eq!(refused_state.try_get::<String>("", "runtime")?, "custom");
    assert_eq!(
        refused_state.try_get::<Option<String>>("", "image")?,
        Some("registry.example/custom:latest".to_string())
    );
    assert_eq!(refused_state.try_get::<f64>("", "cpu_limit")?, 12.0);
    assert!(refused_state.try_get::<bool>("", "migration_unapplied")?);

    db.execute_unprepared(&format!(
        "UPDATE ai_application_workspaces \
         SET runtime = 'node', image = NULL, cpu_limit = 2 \
         WHERE application_id = {application_id}"
    ))
    .await?;
    Migrator::up(&db, Some(3)).await?;

    async fn schema_ready(db: &DatabaseConnection) -> anyhow::Result<bool> {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT \
                   to_regclass('ai_applications') IS NOT NULL \
                   AND to_regclass('ai_application_workspaces') IS NOT NULL \
                   AND to_regclass('uq_sandboxes_active_application_workspace') IS NOT NULL \
                   AND EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_name = 'ai_conversations' AND column_name = 'turn_status') \
                   AND EXISTS (SELECT 1 FROM pg_constraint \
                     WHERE conname = 'ai_application_workspaces_image_check') \
                   AND EXISTS (SELECT 1 FROM pg_constraint \
                     WHERE conname = 'chk_ai_conversations_single_context') AS ready"
                    .to_string(),
            ))
            .await?
            .expect("AI workspace schema state");
        Ok(row.try_get("", "ready")?)
    }

    assert!(schema_ready(&db).await?);
    let backfill = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT \
                   (SELECT project_id IS NULL FROM ai_conversations \
                     WHERE public_id = 'conversation_migration') AS conversation_unscoped, \
                   (SELECT count(*)::int = 1 FROM ai_application_projects \
                     WHERE application_id = {application_id} AND is_primary) AS one_primary, \
                   EXISTS (SELECT 1 FROM ai_application_workspaces \
                     WHERE application_id = {application_id}) AS workspace_created"
            ),
        ))
        .await?
        .expect("AI workspace backfill state");
    assert!(backfill.try_get::<bool>("", "conversation_unscoped")?);
    assert!(backfill.try_get::<bool>("", "one_primary")?);
    assert!(backfill.try_get::<bool>("", "workspace_created")?);

    let unsafe_limit = db
        .execute_unprepared(&format!(
            "UPDATE ai_application_workspaces SET disk_limit_mb = 65537 \
             WHERE application_id = {application_id}"
        ))
        .await;
    assert!(
        unsafe_limit.is_err(),
        "the hardened resource ceiling must be enforced by PostgreSQL"
    );

    // Remove the application fixture (and its cascading conversation), then
    // prove the user-owned migration refuses a destructive rollback while a
    // global conversation still exists. Earlier reverse migrations may
    // complete before that refusal, so finish the remaining three only after
    // the protected row is removed.
    db.execute_unprepared(&format!(
        "DELETE FROM ai_applications WHERE id = {application_id}; \
         INSERT INTO ai_conversations \
           (public_id, project_id, application_id, context_type, context_id, created_by) \
         VALUES ('global_migration', NULL, NULL, 'global', 'global', {user_id});"
    ))
    .await?;
    let refusal = Migrator::down(&db, Some(chain.len() as u32))
        .await
        .expect_err("rollback must preserve global conversation history");
    assert!(
        refusal
            .to_string()
            .contains("cannot roll back user-owned AI conversations"),
        "rollback should explain how to preserve or reassign history: {refusal}"
    );
    db.execute_unprepared("DELETE FROM ai_conversations WHERE public_id = 'global_migration'")
        .await?;
    Migrator::down(&db, Some(3)).await?;
    assert!(!schema_ready(&db).await?);
    Migrator::up(&db, Some(chain.len() as u32)).await?;
    assert!(schema_ready(&db).await?);

    Ok(())
}

#[tokio::test]
async fn test_control_plane_overlay_allocation_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping control-plane overlay migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };

    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;
    let target = "m20260827_000001_add_control_plane_overlay_allocation";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert_eq!(control_plane_overlay_column_count(&db).await?, 0);

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(control_plane_overlay_column_count(&db).await?, 3);
    db.execute_unprepared(
        "UPDATE network_config SET \
         control_plane_compute_cidr = '172.20.255.0/24', \
         control_plane_underlay_address = '10.200.4.2' WHERE id = 1",
    )
    .await?;

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(control_plane_overlay_column_count(&db).await?, 0);

    Ok(())
}

async fn control_plane_overlay_column_count(db: &DatabaseConnection) -> anyhow::Result<i32> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS n FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'network_config' \
               AND column_name IN ('control_plane_compute_cidr', \
                                   'control_plane_underlay_address', \
                                   'control_plane_overlay_ready')"
                .to_string(),
        ))
        .await?
        .expect("network_config column count");
    Ok(row.try_get("", "n")?)
}

// ============================================================================
// Helpers shared by the cloud-funnel reversibility tests below.
// ============================================================================

/// Returns true when `table.column` exists in the public schema.
async fn column_exists(db: &DatabaseConnection, table: &str, column: &str) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2) AS present",
            [table.into(), column.into()],
        ))
        .await?
        .expect("column_exists query returned no row");
    Ok(row.try_get::<bool>("", "present")?)
}

/// Returns true when `table` exists in the public schema.
async fn table_exists_in_db(db: &DatabaseConnection, table: &str) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name = $1) AS present",
            [table.into()],
        ))
        .await?
        .expect("table_exists query returned no row");
    Ok(row.try_get::<bool>("", "present")?)
}

/// Returns true when a pg_constraint with `conname = constraint_name` exists.
async fn pg_constraint_exists(
    db: &DatabaseConnection,
    constraint_name: &str,
) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = $1) AS present",
            [constraint_name.into()],
        ))
        .await?
        .expect("pg_constraint_exists query returned no row");
    Ok(row.try_get::<bool>("", "present")?)
}

// ============================================================================
// Reversibility tests — one per new migration introduced by this PR.
//
// Template: `test_control_plane_overlay_allocation_migration_is_reversible`
// (up N migrations, assert pre-state; up 1 more, assert post-state;
//  down 1, assert pre-state again).
// ============================================================================

/// m20260810_000001_create_cloud_backup_mirror_states
/// Creates: cloud_backup_mirror_states, cloud_backup_mirror_cursors
#[tokio::test]
async fn test_cloud_backup_mirror_states_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping cloud_backup_mirror_states reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260810_000001_create_cloud_backup_mirror_states";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!table_exists_in_db(&db, "cloud_backup_mirror_states").await?);
    assert!(!table_exists_in_db(&db, "cloud_backup_mirror_cursors").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "cloud_backup_mirror_states").await?);
    assert!(table_exists_in_db(&db, "cloud_backup_mirror_cursors").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "cloud_backup_mirror_states").await?);
    assert!(!table_exists_in_db(&db, "cloud_backup_mirror_cursors").await?);
    Ok(())
}

/// m20260827_000002_add_control_plane_setup_generation
/// Adds: network_config.control_plane_setup_generation
#[tokio::test]
async fn test_control_plane_setup_generation_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping control_plane_setup_generation reversibility test: Docker unavailable: {e}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260827_000002_add_control_plane_setup_generation";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "network_config", "control_plane_setup_generation").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "network_config", "control_plane_setup_generation").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "network_config", "control_plane_setup_generation").await?);
    Ok(())
}

/// m20260830_000001_add_managed_by_cloud_to_s3_sources
/// Adds: s3_sources.managed_by_cloud
#[tokio::test]
async fn test_managed_by_cloud_s3_source_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping managed_by_cloud_s3_source reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260830_000001_add_managed_by_cloud_to_s3_sources";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "s3_sources", "managed_by_cloud").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "s3_sources", "managed_by_cloud").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "s3_sources", "managed_by_cloud").await?);
    Ok(())
}

/// m20260901_000001_add_cloud_telemetry_fidelity
/// Adds: projects.cloud_telemetry_fidelity, projects.cloud_telemetry_attribute_allowlist
#[tokio::test]
async fn test_cloud_telemetry_fidelity_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping cloud_telemetry_fidelity reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000001_add_cloud_telemetry_fidelity";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "projects", "cloud_telemetry_fidelity").await?);
    assert!(!column_exists(&db, "projects", "cloud_telemetry_attribute_allowlist").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "cloud_telemetry_fidelity").await?);
    assert!(column_exists(&db, "projects", "cloud_telemetry_attribute_allowlist").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "projects", "cloud_telemetry_fidelity").await?);
    assert!(!column_exists(&db, "projects", "cloud_telemetry_attribute_allowlist").await?);
    Ok(())
}

/// m20260901_000002_create_cloud_telemetry_backfills
/// Creates: cloud_telemetry_backfills
#[tokio::test]
async fn test_cloud_telemetry_backfills_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping cloud_telemetry_backfills reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000002_create_cloud_telemetry_backfills";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!table_exists_in_db(&db, "cloud_telemetry_backfills").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "cloud_telemetry_backfills").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "cloud_telemetry_backfills").await?);
    Ok(())
}

/// m20260901_000003_constrain_cloud_telemetry_fidelity
/// Adds: CHECK constraint projects_cloud_telemetry_fidelity_valid on projects
#[tokio::test]
async fn test_constrain_cloud_telemetry_fidelity_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping constrain_cloud_telemetry_fidelity reversibility test: Docker unavailable: {e}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000003_constrain_cloud_telemetry_fidelity";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!pg_constraint_exists(&db, "projects_cloud_telemetry_fidelity_valid").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(pg_constraint_exists(&db, "projects_cloud_telemetry_fidelity_valid").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!pg_constraint_exists(&db, "projects_cloud_telemetry_fidelity_valid").await?);
    Ok(())
}

/// m20260901_000004_create_cloud_span_outbox
/// Creates: cloud_span_outbox (later renamed to cloud_telemetry_outbox by 000903_000001)
#[tokio::test]
async fn test_cloud_span_outbox_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping cloud_span_outbox reversibility test: Docker unavailable: {e}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000004_create_cloud_span_outbox";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!table_exists_in_db(&db, "cloud_span_outbox").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "cloud_span_outbox").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "cloud_span_outbox").await?);
    Ok(())
}

/// m20260901_000005_add_cloud_telemetry_write_mode
/// Adds: projects.cloud_telemetry_write_mode
#[tokio::test]
async fn test_cloud_telemetry_write_mode_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping cloud_telemetry_write_mode reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000005_add_cloud_telemetry_write_mode";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "projects", "cloud_telemetry_write_mode").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "cloud_telemetry_write_mode").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "projects", "cloud_telemetry_write_mode").await?);
    Ok(())
}

/// m20260901_000006_create_telemetry_write_ledger
/// Creates: project_telemetry_write_intervals, telemetry_gap_windows
#[tokio::test]
async fn test_telemetry_write_ledger_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping telemetry_write_ledger reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000006_create_telemetry_write_ledger";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!table_exists_in_db(&db, "project_telemetry_write_intervals").await?);
    assert!(!table_exists_in_db(&db, "telemetry_gap_windows").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_telemetry_write_intervals").await?);
    assert!(table_exists_in_db(&db, "telemetry_gap_windows").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "project_telemetry_write_intervals").await?);
    assert!(!table_exists_in_db(&db, "telemetry_gap_windows").await?);
    Ok(())
}

/// m20260901_000007_create_cloud_telemetry_bulk_jobs
/// Creates: cloud_telemetry_bulk_jobs, cloud_telemetry_bulk_job_projects
/// Also adds bulk_job_id column to cloud_telemetry_backfills.
#[tokio::test]
async fn test_cloud_telemetry_bulk_jobs_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping cloud_telemetry_bulk_jobs reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260901_000007_create_cloud_telemetry_bulk_jobs";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!table_exists_in_db(&db, "cloud_telemetry_bulk_jobs").await?);
    assert!(!table_exists_in_db(&db, "cloud_telemetry_bulk_job_projects").await?);
    assert!(!column_exists(&db, "cloud_telemetry_backfills", "bulk_job_id").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "cloud_telemetry_bulk_jobs").await?);
    assert!(table_exists_in_db(&db, "cloud_telemetry_bulk_job_projects").await?);
    assert!(column_exists(&db, "cloud_telemetry_backfills", "bulk_job_id").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "cloud_telemetry_bulk_jobs").await?);
    assert!(!table_exists_in_db(&db, "cloud_telemetry_bulk_job_projects").await?);
    assert!(!column_exists(&db, "cloud_telemetry_backfills", "bulk_job_id").await?);
    Ok(())
}

/// m20260902_000001_add_session_token_to_s3_sources
/// Adds: s3_sources.session_token, s3_sources.credentials_expire_at
#[tokio::test]
async fn test_session_token_s3_source_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping session_token_s3_source reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260902_000001_add_session_token_to_s3_sources";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "s3_sources", "session_token").await?);
    assert!(!column_exists(&db, "s3_sources", "credentials_expire_at").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "s3_sources", "session_token").await?);
    assert!(column_exists(&db, "s3_sources", "credentials_expire_at").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "s3_sources", "session_token").await?);
    assert!(!column_exists(&db, "s3_sources", "credentials_expire_at").await?);
    Ok(())
}

/// m20260903_000001_generalize_cloud_telemetry_outbox
/// Renames cloud_span_outbox → cloud_telemetry_outbox, adds entity_type column.
#[tokio::test]
async fn test_generalize_cloud_telemetry_outbox_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping generalize_cloud_telemetry_outbox reversibility test: Docker unavailable: {e}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260903_000001_generalize_cloud_telemetry_outbox";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    // Before: the table is cloud_span_outbox (created by 000904_000004), no entity_type.
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(
        table_exists_in_db(&db, "cloud_span_outbox").await?,
        "cloud_span_outbox must exist before the rename"
    );
    assert!(
        !table_exists_in_db(&db, "cloud_telemetry_outbox").await?,
        "cloud_telemetry_outbox must not yet exist"
    );
    assert!(!column_exists(&db, "cloud_span_outbox", "entity_type").await?);
    // After: renamed to cloud_telemetry_outbox with entity_type column.
    Migrator::up(&db, Some(1)).await?;
    assert!(
        !table_exists_in_db(&db, "cloud_span_outbox").await?,
        "cloud_span_outbox must be gone after rename"
    );
    assert!(
        table_exists_in_db(&db, "cloud_telemetry_outbox").await?,
        "cloud_telemetry_outbox must exist after rename"
    );
    assert!(column_exists(&db, "cloud_telemetry_outbox", "entity_type").await?);
    // After rollback: renamed back to cloud_span_outbox, entity_type gone.
    Migrator::down(&db, Some(1)).await?;
    assert!(
        table_exists_in_db(&db, "cloud_span_outbox").await?,
        "cloud_span_outbox must be restored by down()"
    );
    assert!(
        !table_exists_in_db(&db, "cloud_telemetry_outbox").await?,
        "cloud_telemetry_outbox must be gone after down()"
    );
    assert!(!column_exists(&db, "cloud_span_outbox", "entity_type").await?);
    Ok(())
}

/// m20260903_000002_add_signal_group_to_write_intervals
/// Adds: project_telemetry_write_intervals.signal_group
#[tokio::test]
async fn test_signal_group_write_intervals_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping signal_group_write_intervals reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260903_000002_add_signal_group_to_write_intervals";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "project_telemetry_write_intervals", "signal_group").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "project_telemetry_write_intervals", "signal_group").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "project_telemetry_write_intervals", "signal_group").await?);
    Ok(())
}

/// m20260903_000003_add_cloud_analytics_write_mode
/// Adds: projects.cloud_analytics_write_mode
#[tokio::test]
async fn test_cloud_analytics_write_mode_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping cloud_analytics_write_mode reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260903_000003_add_cloud_analytics_write_mode";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "projects", "cloud_analytics_write_mode").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "cloud_analytics_write_mode").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "projects", "cloud_analytics_write_mode").await?);
    Ok(())
}

/// m20260903_000004_add_target_table_and_payload_row_to_outbox
/// Adds: cloud_telemetry_outbox.target_table, cloud_telemetry_outbox.payload_row
#[tokio::test]
async fn test_outbox_payload_columns_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping outbox_payload_columns reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260903_000004_add_target_table_and_payload_row_to_outbox";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    // cloud_telemetry_outbox already exists at this point (created by 000901_000004,
    // renamed by 000903_000001); target_table and payload_row are absent.
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "cloud_telemetry_outbox", "target_table").await?);
    assert!(!column_exists(&db, "cloud_telemetry_outbox", "payload_row").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "cloud_telemetry_outbox", "target_table").await?);
    assert!(column_exists(&db, "cloud_telemetry_outbox", "payload_row").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "cloud_telemetry_outbox", "target_table").await?);
    assert!(!column_exists(&db, "cloud_telemetry_outbox", "payload_row").await?);
    Ok(())
}

/// m20260904_000001_add_lifecycle_reconcile_failed_at_to_s3_sources
/// Adds: s3_sources.lifecycle_reconcile_failed_at
#[tokio::test]
async fn test_lifecycle_reconcile_failed_at_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping lifecycle_reconcile_failed_at reversibility test: Docker unavailable: {e}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260904_000001_add_lifecycle_reconcile_failed_at_to_s3_sources";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "s3_sources", "lifecycle_reconcile_failed_at").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "s3_sources", "lifecycle_reconcile_failed_at").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "s3_sources", "lifecycle_reconcile_failed_at").await?);
    Ok(())
}

/// m20260904_000002_add_lifecycle_reconcile_generation_to_s3_sources
/// Adds: s3_sources.lifecycle_reconcile_generation
#[tokio::test]
async fn test_lifecycle_reconcile_generation_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Skipping lifecycle_reconcile_generation reversibility test: Docker unavailable: {e}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260904_000002_add_lifecycle_reconcile_generation_to_s3_sources";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "s3_sources", "lifecycle_reconcile_generation").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "s3_sources", "lifecycle_reconcile_generation").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "s3_sources", "lifecycle_reconcile_generation").await?);
    Ok(())
}

/// m20260904_000003_add_continuous_archive_source_to_external_services
/// Adds: external_services.continuous_archive_s3_source_id,
///       external_services.continuous_archive_pinned_at
#[tokio::test]
async fn test_continuous_archive_source_migration_is_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Skipping continuous_archive_source reversibility test: Docker unavailable: {e}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20260904_000003_add_continuous_archive_source_to_external_services";
    let pre = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found"));
    Migrator::up(&db, Some(pre as u32)).await?;
    assert!(!column_exists(&db, "external_services", "continuous_archive_s3_source_id").await?);
    assert!(!column_exists(&db, "external_services", "continuous_archive_pinned_at").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "external_services", "continuous_archive_s3_source_id").await?);
    assert!(column_exists(&db, "external_services", "continuous_archive_pinned_at").await?);
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "external_services", "continuous_archive_s3_source_id").await?);
    assert!(!column_exists(&db, "external_services", "continuous_archive_pinned_at").await?);
    Ok(())
}

#[tokio::test]
async fn test_trace_summary_create_and_upgrade_reconciliation() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping trace-summary reconciliation test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let create_name = "m20260603_000001_create_otel_trace_summaries";
    let pre_create = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == create_name)
        .unwrap_or_else(|| panic!("migration {create_name} not found"));
    Migrator::up(&db, Some(pre_create as u32)).await?;

    db.execute_unprepared(
        "INSERT INTO otel_spans \
         (project_id, service_name, trace_id, span_id, parent_span_id, name, kind, \
          start_time, end_time, duration_ms, status_code, attributes, events) VALUES \
         (77, 'gateway', 'cross-day', 'root', NULL, 'POST /jobs', 'SERVER', \
          '2026-09-14 23:59:59+00', '2026-09-15 00:00:00+00', 10, 'OK', '{}', '[]'), \
         (77, 'worker', 'cross-day', 'child', 'root', 'job', 'CONSUMER', \
          '2026-09-15 00:00:01+00', '2026-09-15 00:00:02+00', 50, 'ERROR', '{}', '[]'), \
         (77, 'worker-z', 'rootless', 'z-span', 'missing', 'z child', 'CLIENT', \
          '2026-09-15 00:00:01+00', '2026-09-15 00:00:02+00', 30, 'OK', '{}', '[]'), \
         (77, 'worker-a', 'rootless', 'a-span', 'missing', 'a child', 'PRODUCER', \
          '2026-09-14 23:59:59+00', '2026-09-15 00:00:00+00', 30, 'OK', '{}', '[]')",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let cross = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT identity_span_id, root_span_name, \
                    last_span_start_time = TIMESTAMPTZ '2026-09-15 00:00:01+00' \
                        AS last_span_start_matches, \
                    span_count, error_count, has_root \
             FROM otel_trace_summaries WHERE project_id = 77 AND trace_id = 'cross-day'"
                .to_string(),
        ))
        .await?
        .expect("cross-day summary exists");
    assert_eq!(cross.try_get::<String>("", "identity_span_id")?, "root");
    assert_eq!(cross.try_get::<String>("", "root_span_name")?, "POST /jobs");
    assert!(cross.try_get::<bool>("", "last_span_start_matches")?);
    assert_eq!(cross.try_get::<i64>("", "span_count")?, 2);
    assert_eq!(cross.try_get::<i64>("", "error_count")?, 1);
    assert!(cross.try_get::<bool>("", "has_root")?);

    let manager = SchemaManager::new(&db);
    ReconcileOtelTraceSummariesMigration.up(&manager).await?;
    let count_before_damage: i64 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*)::BIGINT AS count FROM otel_trace_summaries".to_string(),
        ))
        .await?
        .expect("summary count row exists")
        .try_get("", "count")?;
    assert_eq!(
        count_before_damage, 2,
        "column-present path must be a no-op"
    );

    db.execute_unprepared(
        "ALTER TABLE otel_trace_summaries DROP COLUMN identity_span_id; \
         ALTER TABLE otel_trace_summaries DROP COLUMN last_span_start_time; \
         DELETE FROM otel_trace_summaries WHERE trace_id = 'rootless'; \
         UPDATE otel_trace_summaries SET span_count = 99, error_count = 99, \
             root_span_name = 'stale' WHERE trace_id = 'cross-day'",
    )
    .await?;
    ReconcileOtelTraceSummariesMigration.up(&manager).await?;
    let state = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT watermark, completed FROM otel_trace_summary_rebuild_state \
             WHERE singleton"
                .to_string(),
        ))
        .await?
        .expect("old schema must enqueue reconciliation");
    assert!(state.try_get::<Option<i64>>("", "watermark")?.is_none());
    assert!(!state.try_get::<bool>("", "completed")?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Macro: standard container spin-up so tests don't repeat 15 lines each
// ---------------------------------------------------------------------------
macro_rules! start_pg_container {
    ($test_name:expr) => {{
        if external_db_configured() {
            println!("Skipping {}: external database configured", $test_name);
            return Ok(());
        }
        match GenericImage::new("timescale/timescaledb-ha", "pg18")
            .with_wait_for(postgres_ready_wait_for())
            .with_exposed_port(ContainerPort::Tcp(5432))
            .with_env_var("POSTGRES_DB", "postgres")
            .with_env_var("POSTGRES_USER", "postgres")
            .with_env_var("POSTGRES_PASSWORD", "postgres")
            .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
            .with_cmd(vec![
                "postgres",
                "-c",
                "timescaledb.max_background_workers=0",
            ])
            .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
            .with_test_labels()
            .start()
            .await
        {
            Ok(container) => container,
            Err(error) => {
                eprintln!("Skipping {}: Docker unavailable: {error}", $test_name);
                return Ok(());
            }
        }
    }};
}

// ---------------------------------------------------------------------------
// m20260928_000001 — project_groups + project_group_members
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_project_groups_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_groups_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260928_000001_create_project_groups";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    // Apply everything before the target.
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists_in_db(&db, "project_groups").await?);
    assert!(!table_exists_in_db(&db, "project_group_members").await?);

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_groups").await?);
    assert!(table_exists_in_db(&db, "project_group_members").await?);

    // Insert a group and a membership row to exercise the FK.
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, \
          created_at, updated_at, slug) \
         VALUES ('pg-test-service', '', '', '.', 'main', 'nodejs', now(), now(), 'pg-test-svc')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO project_groups (name, slug) VALUES ('My Project', 'my-project')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO project_group_members (project_id, group_id) \
         SELECT p.id, g.id FROM projects p, project_groups g \
         WHERE p.slug = 'pg-test-svc' AND g.slug = 'my-project'",
    )
    .await?;

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "project_groups").await?);
    assert!(!table_exists_in_db(&db, "project_group_members").await?);

    // Up again — idempotent.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_groups").await?);
    assert!(table_exists_in_db(&db, "project_group_members").await?);

    Ok(())
}

// ---------------------------------------------------------------------------
// m20270101_000001 — alarm_notifications
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_alarm_notifications_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_alarm_notifications_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20270101_000001_alarm_notifications";
    let before = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(before as u32)).await?;
    assert!(!table_exists_in_db(&db, "alarm_notifications").await?);
    // An alarm from before the migration.
    db.execute_unprepared(
        "INSERT INTO alarms (id, alarm_type, severity, status, title, fired_at) \
         VALUES (41, 'disk_space_low', 'warning', 'firing', 'Disk is filling up', now())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let store = |id: &str, kind: &str| {
        format!(
            "INSERT INTO alarm_notifications \
             (alarm_id, alarm_ids, kind, order_key, notification_id, severity) \
             VALUES (41, ARRAY[41], '{kind}', 'alarm:41', '{id}', 'warning')"
        )
    };
    db.execute_unprepared(&store("one", "fired")).await?;
    assert!(
        db.execute_unprepared(&store("one", "fired")).await.is_err(),
        "an id is stored once"
    );
    assert!(
        db.execute_unprepared(&store("two", "other")).await.is_err(),
        "only known kinds"
    );
    let pending = "SELECT count(*) AS n FROM alarm_notifications \
                   WHERE status = 'pending' AND attempts = 0 AND next_attempt_at <= now()";
    let count = |rows: Option<sea_orm::QueryResult>| -> anyhow::Result<i64> {
        Ok(rows.expect("a count").try_get("", "n")?)
    };
    let query = || {
        db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            pending,
        ))
    };
    assert_eq!(count(query().await?)?, 1, "due as soon as it is stored");
    // Deleting an alarm deletes what it owed.
    db.execute_unprepared("DELETE FROM alarms WHERE id = 41")
        .await?;
    assert_eq!(count(query().await?)?, 0);

    roll_back_through(&db, target).await?;
    assert!(!table_exists_in_db(&db, "alarm_notifications").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "alarm_notifications").await?);
    Ok(())
}

// ---------------------------------------------------------------------------
// m20260928_000002 — project_group_env_vars
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_project_group_env_vars_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_group_env_vars_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260928_000002_create_project_group_env_vars";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists_in_db(&db, "project_group_env_vars").await?);

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_group_env_vars").await?);

    // The include_in_preview column must default to FALSE.
    let default_val: String = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_default \
             FROM information_schema.columns \
             WHERE table_schema = 'public' \
               AND table_name = 'project_group_env_vars' \
               AND column_name = 'include_in_preview'"
                .to_string(),
        ))
        .await?
        .expect("include_in_preview column exists")
        .try_get("", "column_default")?;
    assert_eq!(
        default_val, "false",
        "include_in_preview must default to false to prevent secret leakage into previews"
    );

    // Insert a group and a group var; verify include_in_preview defaults to false.
    db.execute_unprepared(
        "INSERT INTO project_groups (name, slug) VALUES ('Env Test', 'env-test-group')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO project_group_env_vars (group_id, key, value) \
         SELECT id, 'API_URL', 'encrypted_val' FROM project_groups \
         WHERE slug = 'env-test-group'",
    )
    .await?;
    let in_preview: bool = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT include_in_preview FROM project_group_env_vars WHERE key = 'API_URL'"
                .to_string(),
        ))
        .await?
        .expect("env var row exists")
        .try_get("", "include_in_preview")?;
    assert!(
        !in_preview,
        "group env vars must default include_in_preview=false"
    );

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "project_group_env_vars").await?);

    // Up again.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_group_env_vars").await?);

    Ok(())
}

// ---------------------------------------------------------------------------
// m20260928_000003 — project_groups repository columns + inherits_repository
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_project_group_repository_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_group_repository_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260928_000003_add_project_group_repository";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!column_exists(&db, "project_groups", "repo_owner").await?);
    assert!(!column_exists(&db, "project_group_members", "inherits_repository").await?);

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "project_groups", "repo_owner").await?);
    assert!(column_exists(&db, "project_groups", "repo_name").await?);
    assert!(column_exists(&db, "project_groups", "main_branch").await?);
    assert!(column_exists(&db, "project_groups", "public_provider").await?);
    assert!(column_exists(&db, "project_group_members", "inherits_repository").await?);

    // A group with partial repo columns must be rejected (all-or-nothing
    // is enforced by ck_project_groups_repository).
    let partial = db
        .execute_unprepared(
            "INSERT INTO project_groups (name, slug, repo_owner) \
             VALUES ('Bad', 'bad-repo', 'owner-only')",
        )
        .await;
    assert!(
        partial.is_err(),
        "partial repository columns must be rejected"
    );

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "project_groups", "repo_owner").await?);
    assert!(!column_exists(&db, "project_group_members", "inherits_repository").await?);

    // Up again.
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "project_groups", "repo_owner").await?);
    assert!(column_exists(&db, "project_group_members", "inherits_repository").await?);

    Ok(())
}

// ---------------------------------------------------------------------------
// m20260928_000004 — project_group_routes + triggers
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_project_group_routes_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_group_routes_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260928_000004_create_project_group_routes";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists_in_db(&db, "project_group_routes").await?);

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_group_routes").await?);

    // Insert two services and a group.
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, \
          created_at, updated_at, slug) VALUES \
         ('frontend', '', '', '.', 'main', 'nodejs', now(), now(), 'routes-frontend'), \
         ('backend',  '', '', '.', 'main', 'nodejs', now(), now(), 'routes-backend')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO project_groups (name, slug) VALUES ('Routes Project', 'routes-project')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO project_group_members (project_id, group_id) \
         SELECT p.id, g.id FROM projects p, project_groups g \
         WHERE p.slug IN ('routes-frontend','routes-backend') \
           AND g.slug = 'routes-project'",
    )
    .await?;

    // A route referencing only members must succeed.
    db.execute_unprepared(
        "INSERT INTO project_group_routes \
         (group_id, source_project_id, target_project_id, path_prefix) \
         SELECT g.id, f.id, b.id, '/api' \
         FROM project_groups g, projects f, projects b \
         WHERE g.slug = 'routes-project' \
           AND f.slug = 'routes-frontend' \
           AND b.slug = 'routes-backend'",
    )
    .await?;

    // A route with source and target both being the same project must fail.
    let self_route = db
        .execute_unprepared(
            "INSERT INTO project_group_routes \
             (group_id, source_project_id, target_project_id, path_prefix) \
             SELECT g.id, f.id, f.id, '/same' \
             FROM project_groups g, projects f \
             WHERE g.slug = 'routes-project' AND f.slug = 'routes-frontend'",
        )
        .await;
    assert!(self_route.is_err(), "source == target must be rejected");

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "project_group_routes").await?);

    // Up again — all triggers and functions recreated idempotently.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "project_group_routes").await?);

    Ok(())
}

/// Seeds two member projects (`frontend`, `backend`) of one group, and returns
/// `(group_id, frontend_id, backend_id)`, for the route/membership race tests.
async fn seed_group_with_two_members(
    db: &DatabaseConnection,
    suffix: &str,
) -> anyhow::Result<(i32, i32, i32)> {
    use sea_orm::{DatabaseBackend, Statement};
    let ids = |rows: Vec<sea_orm::QueryResult>| -> anyhow::Result<i32> {
        let row = rows
            .first()
            .ok_or_else(|| anyhow::anyhow!("insert returned no row"))?;
        Ok(row.try_get_by_index::<i32>(0)?)
    };
    let mut project_ids = Vec::new();
    for name in ["frontend", "backend"] {
        let rows = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "INSERT INTO projects \
                     (name, repo_name, repo_owner, directory, main_branch, preset, \
                      created_at, updated_at, slug) \
                     VALUES ('{name}', '', '', '.', 'main', 'nodejs', now(), now(), \
                             'race-{suffix}-{name}') RETURNING id"
                ),
            ))
            .await?;
        project_ids.push(ids(rows)?);
    }
    let rows = db
        .query_all(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "INSERT INTO project_groups (name, slug) \
                 VALUES ('Race {suffix}', 'race-{suffix}') RETURNING id"
            ),
        ))
        .await?;
    let group_id = ids(rows)?;
    for project_id in &project_ids {
        db.execute_unprepared(&format!(
            "INSERT INTO project_group_members (project_id, group_id) \
             VALUES ({project_id}, {group_id})"
        ))
        .await?;
    }
    Ok((group_id, project_ids[0], project_ids[1]))
}

async fn route_count(db: &DatabaseConnection, group_id: i32) -> anyhow::Result<i64> {
    use sea_orm::{DatabaseBackend, Statement};
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!("SELECT COUNT(*) FROM project_group_routes WHERE group_id = {group_id}"),
        ))
        .await?
        .ok_or_else(|| anyhow::anyhow!("count returned no row"))?;
    Ok(row.try_get_by_index::<i64>(0)?)
}

/// A route insert that overlaps an uncommitted membership delete must not
/// commit a route for the departed member (the trigger's membership read has
/// to wait on the in-flight delete and then see it).
#[tokio::test]
async fn test_project_group_route_insert_waits_for_concurrent_membership_delete(
) -> anyhow::Result<()> {
    use sea_orm::TransactionTrait;
    use std::time::Duration;

    let container = start_pg_container!(
        "test_project_group_route_insert_waits_for_concurrent_membership_delete"
    );
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    let db = std::sync::Arc::new(db);
    let (group_id, frontend, backend) = seed_group_with_two_members(&db, "insert-waits").await?;

    // Transaction 1 removes `backend` from the group but has not committed.
    let leaver = db.begin().await?;
    leaver
        .execute_unprepared(&format!(
            "DELETE FROM project_group_members WHERE project_id = {backend}"
        ))
        .await?;

    // Transaction 2 inserts a route to it. It has to wait for transaction 1.
    let inserter_db = std::sync::Arc::clone(&db);
    let inserter = tokio::spawn(async move {
        let txn = inserter_db.begin().await?;
        txn.execute_unprepared(&format!(
            "INSERT INTO project_group_routes \
             (group_id, source_project_id, target_project_id, path_prefix) \
             VALUES ({group_id}, {frontend}, {backend}, '/api')"
        ))
        .await?;
        txn.commit().await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !inserter.is_finished(),
        "the route insert must block on the uncommitted membership delete"
    );

    leaver.commit().await?;
    let outcome = tokio::time::timeout(Duration::from_secs(20), inserter).await??;
    let err = outcome.expect_err("the route must be rejected once the member has left");
    assert!(
        err.to_string().contains("is not a member of group"),
        "unexpected error: {err}"
    );
    assert_eq!(route_count(&db, group_id).await?, 0);
    Ok(())
}

/// The reverse order: a membership delete that overlaps an uncommitted route
/// insert must wait for it and then drop the committed route, so no route
/// survives between ex-members.
#[tokio::test]
async fn test_project_group_membership_delete_waits_for_concurrent_route_insert(
) -> anyhow::Result<()> {
    use sea_orm::TransactionTrait;
    use std::time::Duration;

    let container = start_pg_container!(
        "test_project_group_membership_delete_waits_for_concurrent_route_insert"
    );
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    let db = std::sync::Arc::new(db);

    // Both a delete and a move to another group must serialize behind the
    // route insert.
    for (suffix, statement) in [("delete-waits", None), ("move-waits", Some("move"))] {
        let (group_id, frontend, backend) = seed_group_with_two_members(&db, suffix).await?;
        let other_group = {
            use sea_orm::{DatabaseBackend, Statement};
            let row = db
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!(
                        "INSERT INTO project_groups (name, slug) \
                         VALUES ('Other {suffix}', 'other-{suffix}') RETURNING id"
                    ),
                ))
                .await?
                .ok_or_else(|| anyhow::anyhow!("insert returned no row"))?;
            row.try_get_by_index::<i32>(0)?
        };

        // Transaction 1 inserts the route and holds it uncommitted.
        let writer = db.begin().await?;
        writer
            .execute_unprepared(&format!(
                "INSERT INTO project_group_routes \
                 (group_id, source_project_id, target_project_id, path_prefix) \
                 VALUES ({group_id}, {frontend}, {backend}, '/api')"
            ))
            .await?;

        // Transaction 2 removes (or moves) `backend`. It has to wait.
        let leaver_db = std::sync::Arc::clone(&db);
        let leave_sql = match statement {
            Some(_) => format!(
                "UPDATE project_group_members SET group_id = {other_group} \
                 WHERE project_id = {backend}"
            ),
            None => format!("DELETE FROM project_group_members WHERE project_id = {backend}"),
        };
        let leaver = tokio::spawn(async move {
            let txn = leaver_db.begin().await?;
            txn.execute_unprepared(&leave_sql).await?;
            txn.commit().await
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !leaver.is_finished(),
            "{suffix}: the membership change must block on the uncommitted route insert"
        );

        writer.commit().await?;
        tokio::time::timeout(Duration::from_secs(20), leaver).await???;
        assert_eq!(
            route_count(&db, group_id).await?,
            0,
            "{suffix}: a route between ex-members must not survive"
        );
    }
    Ok(())
}

/// A project that is in no group has no membership row to lock, so a
/// membership writer's lock on the project row is what a route insert must
/// wait for. Without it the trigger would read "not a member" while the
/// writer's placement is still uncommitted and reject a route that is valid
/// the moment the writer commits; and, worse, the writer could have read the
/// project's routes before the insert and then moved it.
#[tokio::test]
async fn test_project_group_route_insert_waits_for_membership_writers_project_lock(
) -> anyhow::Result<()> {
    use sea_orm::TransactionTrait;
    use std::time::Duration;

    let container = start_pg_container!(
        "test_project_group_route_insert_waits_for_membership_writers_project_lock"
    );
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    let db = std::sync::Arc::new(db);
    let (group_id, frontend, backend) = seed_group_with_two_members(&db, "project-lock").await?;
    // Take `backend` out of the group so it is a project with no membership.
    db.execute_unprepared(&format!(
        "DELETE FROM project_group_members WHERE project_id = {backend}"
    ))
    .await?;

    // The writer locks the project row, as the service layer does, and
    // places it back into the group without committing.
    let writer = db.begin().await?;
    writer
        .execute_unprepared(&format!(
            "SELECT 1 FROM projects WHERE id = {backend} FOR NO KEY UPDATE"
        ))
        .await?;
    writer
        .execute_unprepared(&format!(
            "INSERT INTO project_group_members (project_id, group_id) \
             VALUES ({backend}, {group_id})"
        ))
        .await?;

    let inserter_db = std::sync::Arc::clone(&db);
    let inserter = tokio::spawn(async move {
        inserter_db
            .execute_unprepared(&format!(
                "INSERT INTO project_group_routes \
                 (group_id, source_project_id, target_project_id, path_prefix) \
                 VALUES ({group_id}, {frontend}, {backend}, '/api')"
            ))
            .await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !inserter.is_finished(),
        "the route insert must wait for the writer's lock on the project row"
    );

    writer.commit().await?;
    tokio::time::timeout(Duration::from_secs(20), inserter).await???;
    assert_eq!(route_count(&db, group_id).await?, 1);
    Ok(())
}

/// The reverse: a route insert holds its endpoint project rows `FOR SHARE`
/// until it commits, so a membership writer that starts with the project
/// lock (the service layer's step 1) cannot read the routes around it.
#[tokio::test]
async fn test_project_group_membership_writer_project_lock_waits_for_route_insert(
) -> anyhow::Result<()> {
    use sea_orm::TransactionTrait;
    use std::time::Duration;

    let container = start_pg_container!(
        "test_project_group_membership_writer_project_lock_waits_for_route_insert"
    );
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    let db = std::sync::Arc::new(db);
    let (group_id, frontend, backend) = seed_group_with_two_members(&db, "writer-waits").await?;

    let router = db.begin().await?;
    router
        .execute_unprepared(&format!(
            "INSERT INTO project_group_routes \
             (group_id, source_project_id, target_project_id, path_prefix) \
             VALUES ({group_id}, {frontend}, {backend}, '/api')"
        ))
        .await?;

    let writer_db = std::sync::Arc::clone(&db);
    let writer = tokio::spawn(async move {
        let txn = writer_db.begin().await?;
        // Both endpoints, ascending id, like the service layer.
        txn.execute_unprepared(&format!(
            "SELECT 1 FROM projects WHERE id IN ({frontend}, {backend}) \
             ORDER BY id FOR NO KEY UPDATE"
        ))
        .await?;
        txn.commit().await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !writer.is_finished(),
        "the membership writer's project lock must wait for the uncommitted route insert"
    );

    router.commit().await?;
    tokio::time::timeout(Duration::from_secs(20), writer).await???;
    assert_eq!(route_count(&db, group_id).await?, 1);
    Ok(())
}

// ---------------------------------------------------------------------------
// m20260929_000001 — template_instantiations
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_template_instantiations_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_template_instantiations_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260929_000001_create_template_instantiations";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists_in_db(&db, "template_instantiations").await?);

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "template_instantiations").await?);

    // Insert a user and a minimal instantiation row.
    db.execute_unprepared(
        "INSERT INTO users (name, email, created_at, updated_at) \
         VALUES ('Test User', 'ti-test@example.com', now(), now())",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO template_instantiations \
         (user_id, idempotency_key, kind, name, plan) \
         SELECT id, 'idem-key-1', 'template', 'My App', '{}' \
         FROM users WHERE email = 'ti-test@example.com'",
    )
    .await?;

    // Idempotency constraint: same (user_id, idempotency_key) must fail.
    let duplicate = db
        .execute_unprepared(
            "INSERT INTO template_instantiations \
             (user_id, idempotency_key, kind, name, plan) \
             SELECT id, 'idem-key-1', 'template', 'Duplicate', '{}' \
             FROM users WHERE email = 'ti-test@example.com'",
        )
        .await;
    assert!(
        duplicate.is_err(),
        "duplicate (user_id, idempotency_key) must be rejected"
    );

    // Invalid kind must fail.
    let bad_kind = db
        .execute_unprepared(
            "INSERT INTO template_instantiations \
             (user_id, idempotency_key, kind, name, plan) \
             SELECT id, 'idem-key-bad', 'unknown', 'Bad Kind', '{}' \
             FROM users WHERE email = 'ti-test@example.com'",
        )
        .await;
    assert!(bad_kind.is_err(), "invalid kind must be rejected");

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "template_instantiations").await?);

    // Up again.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "template_instantiations").await?);

    Ok(())
}

// ---------------------------------------------------------------------------
// m20260929_000002 — projects.hosting column
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_project_hosting_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_hosting_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260929_000002_add_project_hosting";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!column_exists(&db, "projects", "hosting").await?);

    // Insert a pre-migration project (no hosting column yet).
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, \
          created_at, updated_at, slug) \
         VALUES ('hosting-test', '', '', '.', 'main', 'nodejs', now(), now(), 'hosting-test')",
    )
    .await?;

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "hosting").await?);

    // Pre-existing project must have been backfilled with 'hosted'.
    let hosting: String = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT hosting FROM projects WHERE slug = 'hosting-test'".to_string(),
        ))
        .await?
        .expect("pre-migration project still present")
        .try_get("", "hosting")?;
    assert_eq!(
        hosting, "hosted",
        "existing projects must default to 'hosted' after migration up"
    );

    // Invalid hosting value must be rejected by the CHECK constraint.
    let bad_hosting = db
        .execute_unprepared(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, \
              created_at, updated_at, slug, hosting) \
             VALUES ('bad-hosting', '', '', '.', 'main', 'nodejs', now(), now(), \
                     'bad-hosting', 'managed')",
        )
        .await;
    assert!(
        bad_hosting.is_err(),
        "invalid hosting value 'managed' must be rejected"
    );

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "projects", "hosting").await?);

    // Up again — constraint must be recreated.
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "hosting").await?);
    let bad_hosting_again = db
        .execute_unprepared(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, \
              created_at, updated_at, slug, hosting) \
             VALUES ('bad-hosting-2', '', '', '.', 'main', 'nodejs', now(), now(), \
                     'bad-hosting-2', 'serverless')",
        )
        .await;
    assert!(
        bad_hosting_again.is_err(),
        "invalid hosting value must still be rejected after re-up"
    );

    Ok(())
}

/// The `instantiation_token` of the project with `slug`.
async fn project_instantiation_token(
    db: &DatabaseConnection,
    slug: &str,
) -> anyhow::Result<Option<String>> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT instantiation_token FROM projects WHERE slug = $1",
            [slug.into()],
        ))
        .await?
        .ok_or_else(|| anyhow::anyhow!("project {slug} not found"))?;
    Ok(row.try_get::<Option<String>>("", "instantiation_token")?)
}

// ---------------------------------------------------------------------------
// m20260930_000001 — projects.instantiation_token column
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_project_instantiation_token_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_instantiation_token_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20260930_000001_add_project_instantiation_token";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));

    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!column_exists(&db, "projects", "instantiation_token").await?);

    // A project that exists before the migration stays valid, with no token.
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, \
          created_at, updated_at, slug) \
         VALUES ('token-test', '', '', '.', 'main', 'nodejs', now(), now(), 'token-test')",
    )
    .await?;

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "instantiation_token").await?);
    assert_eq!(project_instantiation_token(&db, "token-test").await?, None);

    // At most one project can carry a given token; NULL is unconstrained.
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, \
          created_at, updated_at, slug, instantiation_token) \
         VALUES ('owned', '', '', '.', 'main', 'nodejs', now(), now(), 'owned', \
                 'instantiation:7:service:backend')",
    )
    .await?;
    assert_eq!(
        project_instantiation_token(&db, "owned").await?.as_deref(),
        Some("instantiation:7:service:backend")
    );
    let duplicate = db
        .execute_unprepared(
            "INSERT INTO projects \
             (name, repo_name, repo_owner, directory, main_branch, preset, \
              created_at, updated_at, slug, instantiation_token) \
             VALUES ('imposter', '', '', '.', 'main', 'nodejs', now(), now(), 'imposter', \
                     'instantiation:7:service:backend')",
        )
        .await;
    assert!(
        duplicate.is_err(),
        "a second project must not carry an existing instantiation token"
    );
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, \
          created_at, updated_at, slug) \
         VALUES ('plain-2', '', '', '.', 'main', 'nodejs', now(), now(), 'plain-2')",
    )
    .await?;

    // Down.
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "projects", "instantiation_token").await?);

    // Up again.
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "projects", "instantiation_token").await?);
    assert_eq!(project_instantiation_token(&db, "owned").await?, None);

    Ok(())
}

/// ADR 048's migrations (mesh, pairings, SSH enrollments, hubs) roll back to
/// the schema before them and apply again, and the hub tables keep the
/// constraints the control plane relies on.
#[tokio::test]
async fn test_node_mesh_migrations_down_and_reup() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping node mesh migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping node mesh migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;

    let tables = [
        "node_pairings",
        "node_ssh_enrollments",
        "node_mesh_reports",
        "mesh_links",
    ];
    let exists = |table: &'static str| {
        let db = &db;
        async move {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    format!("SELECT to_regclass('public.{table}') IS NOT NULL AS present"),
                ))
                .await?
                .expect("one row");
            anyhow::Ok(row.try_get::<bool>("", "present")?)
        }
    };
    for table in tables {
        assert!(exists(table).await?, "{table} after up");
    }

    // The routing table orders keys by bytes, not by the database locale.
    let collation = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT collation_name FROM information_schema.columns \
             WHERE table_name = 'mesh_links' AND column_name = 'key_a'"
                .to_string(),
        ))
        .await?
        .expect("key_a column");
    assert_eq!(
        collation
            .try_get::<Option<String>>("", "collation_name")?
            .as_deref(),
        Some("C")
    );
    // At most one hub.
    let both = db
        .execute_unprepared(
            "UPDATE network_config SET mesh_hub_control_plane = TRUE, \
             mesh_hub_node_id = (SELECT id FROM nodes LIMIT 1)",
        )
        .await;
    assert!(
        both.is_ok(),
        "no node exists, so the node id is NULL and the update is allowed"
    );
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, labels, \
         capacity, created_at, updated_at) VALUES ('hub-check', 'h', 'https://127.0.0.1:3100', \
         '10.0.0.1', 'worker', 'active', '{}', '{}', NOW(), NOW())",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "UPDATE network_config SET mesh_hub_control_plane = TRUE, \
             mesh_hub_node_id = (SELECT id FROM nodes WHERE name = 'hub-check')",
        )
        .await
        .is_err(),
        "the control plane and a node cannot both be the hub"
    );

    roll_back_through(&db, "m20260928_000001_wireguard_mesh").await?;
    for table in tables {
        assert!(!exists(table).await?, "{table} after down");
    }
    Migrator::up(&db, None).await?;
    for table in tables {
        assert!(exists(table).await?, "{table} after re-up");
    }
    Ok(())
}

/// ADR 056: the compute-pool migration changes only the column default. An
/// existing cluster keeps the pool it stored (here the old default), and the
/// new per-node overlay columns start NULL ("never reported").
#[tokio::test]
async fn test_compute_pool_default_change_keeps_existing_pool() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_compute_pool_default_change_keeps_existing_pool: external database \
             in use"
        );
        return Ok(());
    }

    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
        .expect("Failed to start TimescaleDB container");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261020_000002_compute_pool_collisions";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;

    // An install created before this change: old default, old stored pool.
    db.execute_unprepared(
        "ALTER TABLE network_config ALTER COLUMN compute_pool_cidr SET DEFAULT '172.20.0.0/16'; \
         UPDATE network_config SET compute_pool_cidr = '172.20.0.0/16' WHERE id = 1",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
         labels, capacity, compute_cidr) VALUES \
         ('w1', 'h1', '127.0.0.1', '10.0.0.1', 'worker', 'active', '{}', '{}', '172.20.0.0/24')",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;

    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT compute_pool_cidr, \
                    (SELECT column_default FROM information_schema.columns \
                     WHERE table_name = 'network_config' AND column_name = 'compute_pool_cidr') \
                    AS column_default \
             FROM network_config WHERE id = 1"
                .to_string(),
        ))
        .await?
        .expect("network_config singleton row");
    let pool: String = row.try_get("", "compute_pool_cidr")?;
    let column_default: String = row.try_get("", "column_default")?;
    assert_eq!(pool, "172.20.0.0/16", "an existing pool is never rewritten");
    assert!(
        column_default.contains("10.202.0.0/16"),
        "new clusters default to 10.202.0.0/16, got {column_default}"
    );

    let node = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT compute_cidr, occupied_ranges IS NULL AS no_ranges, \
                    overlay_status IS NULL AS no_status, \
                    overlay_ready_cidr IS NULL AS no_ready \
             FROM nodes WHERE name = 'w1'"
                .to_string(),
        ))
        .await?
        .expect("node row");
    assert_eq!(node.try_get::<String>("", "compute_cidr")?, "172.20.0.0/24");
    assert!(node.try_get::<bool>("", "no_ranges")?);
    assert!(node.try_get::<bool>("", "no_status")?);
    assert!(node.try_get::<bool>("", "no_ready")?);

    // And back: the old default returns, the pool is still untouched.
    Migrator::down(&db, Some(1)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT compute_pool_cidr FROM network_config WHERE id = 1".to_string(),
        ))
        .await?
        .expect("network_config singleton row");
    assert_eq!(
        row.try_get::<String>("", "compute_pool_cidr")?,
        "172.20.0.0/16"
    );
    Ok(())
}

async fn webhook_response_body_column_exists(db: &DatabaseConnection) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (\
                SELECT 1 FROM information_schema.columns \
                WHERE table_schema = 'public' \
                  AND table_name = 'webhook_deliveries' \
                  AND column_name = 'response_body'\
             ) AS present"
                .to_string(),
        ))
        .await?
        .expect("column existence query returns one row");
    Ok(row.try_get::<bool>("", "present")?)
}

/// Dropping `webhook_deliveries.response_body` must keep the delivery history
/// of an existing database, and `down` must bring the column back empty.
#[tokio::test]
async fn test_drop_webhook_response_body_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_drop_webhook_response_body_migration_up_and_down: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "⏭️  Skipping test_drop_webhook_response_body_migration_up_and_down: Docker unavailable ({error})"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20261105_000002_drop_webhook_deliveries_response_body";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(webhook_response_body_column_exists(&db).await?);

    // A delivery written by an older release, with the column populated.
    // Foreign-key triggers are off for this one statement batch so the row
    // does not need a project and webhook behind it.
    db.execute_unprepared(
        "SET session_replication_role = replica; \
         INSERT INTO webhook_deliveries \
            (id, webhook_id, event_type, event_id, payload, success, response_body) \
         VALUES (4242, 1, 'deployment.succeeded', 'event-1', '{}', true, 'old body'); \
         SET session_replication_role = DEFAULT;",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert!(!webhook_response_body_column_exists(&db).await?);
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT event_id FROM webhook_deliveries WHERE id = 4242".to_string(),
        ))
        .await?
        .expect("the delivery row survives the column drop");
    assert_eq!(kept.try_get::<String>("", "event_id")?, "event-1");

    Migrator::down(&db, Some(1)).await?;
    assert!(webhook_response_body_column_exists(&db).await?);
    let restored = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT response_body IS NULL AS empty FROM webhook_deliveries WHERE id = 4242"
                .to_string(),
        ))
        .await?
        .expect("the delivery row survives the rollback");
    assert!(restored.try_get::<bool>("", "empty")?);

    Ok(())
}

async fn table_exists(db: &DatabaseConnection, table: &str) -> anyhow::Result<bool> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (\
                SELECT 1 FROM information_schema.tables \
                WHERE table_schema = 'public' AND table_name = $1\
             ) AS present",
            [table.into()],
        ))
        .await?
        .expect("table existence query returns one row");
    Ok(row.try_get::<bool>("", "present")?)
}

/// The deployment counter table is created empty (each project is seeded on
/// its first allocation), follows its project's deletion, and `down` drops it.
#[tokio::test]
async fn test_project_deployment_counters_migration_up_and_down() -> anyhow::Result<()> {
    const TEST: &str = "test_project_deployment_counters_migration_up_and_down";
    if external_db_configured() {
        println!("⏭️  Skipping {TEST}: using external database via TEMPS_TEST_DATABASE_URL");
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("⏭️  Skipping {TEST}: Docker unavailable ({error})");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20261107_000001_create_project_deployment_counters";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists(&db, "project_deployment_counters").await?);

    db.execute_unprepared(
        "INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, preset, \
         slug, created_at, updated_at) \
         VALUES (4242, 'Counter', 'repo', 'owner', '/', 'main', 'nextjs', 'counter', NOW(), NOW())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists(&db, "project_deployment_counters").await?);

    db.execute_unprepared(
        "INSERT INTO project_deployment_counters (project_id, last_number) VALUES (4242, 5)",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "INSERT INTO project_deployment_counters (project_id, last_number) VALUES (4242, 6)"
        )
        .await
        .is_err(),
        "one counter per project"
    );
    db.execute_unprepared("DELETE FROM projects WHERE id = 4242")
        .await?;
    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS n FROM project_deployment_counters".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(
        remaining.try_get::<i64>("", "n")?,
        0,
        "cascades with the project"
    );

    roll_back_through(&db, target).await?;
    assert!(!table_exists(&db, "project_deployment_counters").await?);

    Ok(())
}

/// An upgrade preserves ordinary OAuth states, while downgrade must discard
/// pending reauthorizations rather than turn them into new-connection grants.
#[tokio::test]
async fn test_git_oauth_reauthorization_migration() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping OAuth migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping OAuth migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261103_000002_git_oauth_reauthorization";
    let before = Migrator::migrations().len() as u32 - steps_back_to(target);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared("INSERT INTO users (id, name, email, created_at, updated_at) VALUES (7001, 'Example user', 'oauth@example.test', now(), now());
        INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at) VALUES (7001, 'Example OAuth', 'gitlab', 'oauth', '{}', true, false, now(), now());
        INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, is_active, created_at, updated_at) VALUES (7001, 7001, 7001, 'example-account', 'User', true, now(), now());
        INSERT INTO oauth_states (state, user_id, provider_id, expires_at, created_at) VALUES ('ordinary-state', 7001, 7001, now() + interval '15 minutes', now())").await?;
    Migrator::up(&db, Some(1)).await?;
    let ordinary = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT connection_id FROM oauth_states WHERE state = 'ordinary-state'".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(ordinary.try_get::<Option<i32>>("", "connection_id")?, None);
    db.execute_unprepared("INSERT INTO oauth_states (state, user_id, provider_id, connection_id, callback_base_url, expires_at, created_at) VALUES ('bound-state', 7001, 7001, 7001, 'https://console.example.test/api', now() + interval '15 minutes', now())").await?;
    Migrator::down(&db, Some(1)).await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT state FROM oauth_states".to_string(),
        ))
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<String>("", "state")?, "ordinary-state");
    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared("INSERT INTO oauth_states (state, user_id, provider_id, connection_id, expires_at, created_at) VALUES ('deleted-connection-state', 7001, 7001, 7001, now() + interval '15 minutes', now()); DELETE FROM git_provider_connections WHERE id = 7001").await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT state FROM oauth_states".to_string(),
        ))
        .await?;
    assert_eq!(
        rows.len(),
        1,
        "deleting the connection must invalidate its pending state"
    );
    Ok(())
}

#[tokio::test]
async fn test_git_connection_refresh_lease_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping refresh lease migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping refresh lease migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let before = Migrator::migrations().len() as u32
        - steps_back_to("m20261107_000005_git_connection_refresh_lease");
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared("INSERT INTO users (id, name, email, created_at, updated_at) VALUES (7101, 'Example user', 'lease@example.test', now(), now());
        INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at) VALUES (7101, 'Example OAuth', 'gitlab', 'oauth', '{}', true, false, now(), now());
        INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, is_active, created_at, updated_at) VALUES (7101, 7101, 7101, 'example-account', 'User', true, now(), now())").await?;

    Migrator::up(&db, Some(1)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT credential_generation, token_refresh_lease_id::text AS lease FROM git_provider_connections WHERE id = 7101".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(row.try_get::<i32>("", "credential_generation")?, 0);
    assert_eq!(row.try_get::<Option<String>>("", "lease")?, None);

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'git_provider_connections' AND column_name IN ('credential_generation', 'token_refresh_lease_id', 'token_refresh_lease_expires_at')".to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "down must remove the lease columns");
    let survivors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM git_provider_connections WHERE id = 7101".to_string(),
        ))
        .await?;
    assert_eq!(survivors.len(), 1, "down must keep the connection row");
    Ok(())
}

async fn connector_host_suffix(db: &DatabaseConnection, id: i32) -> anyhow::Result<Option<String>> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT host_suffix FROM ingress_connectors WHERE id = $1",
            [id.into()],
        ))
        .await?
        .ok_or_else(|| anyhow::anyhow!("ingress connector {id} is gone"))?;
    Ok(row.try_get::<Option<String>>("", "host_suffix")?)
}

#[tokio::test]
async fn test_ingress_connector_host_suffix_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping host suffix migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping host suffix migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let migration = "m20261107_000006_ingress_connector_host_suffix";
    let before = Migrator::migrations().len() as u32 - steps_back_to(migration);
    Migrator::up(&db, Some(before)).await?;
    // A tunnel that existed before the column: it keeps `<label>.<domain>`.
    db.execute_unprepared(
        "INSERT INTO ingress_connectors (id, name, provider, domain, settings, edge_port, auto_publish, status, created_at, updated_at) \
         VALUES (7201, 'homelab', 'cloudflare_tunnel', 'lab.example.com', '{}', 443, true, 'ready', now(), now())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        connector_host_suffix(&db, 7201).await?,
        None,
        "existing tunnels get no suffix"
    );
    db.execute_unprepared("UPDATE ingress_connectors SET host_suffix = 'lab' WHERE id = 7201")
        .await?;
    assert_eq!(
        connector_host_suffix(&db, 7201).await?.as_deref(),
        Some("lab")
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'ingress_connectors' AND column_name = 'host_suffix'".to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "down must remove host_suffix");
    let survivors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM ingress_connectors WHERE id = 7201".to_string(),
        ))
        .await?;
    assert_eq!(survivors.len(), 1, "down must keep the tunnel");
    Ok(())
}

/// ADR-102: every existing S3 source becomes `scoped` (worker nodes never
/// receive its own credential), the column takes only `scoped` or
/// `allow_full`, and down removes it without touching the source.
#[tokio::test]
async fn test_s3_sources_worker_credentials_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping worker credentials migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping worker credentials migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261110_000001_add_s3_sources_worker_credentials";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared(
        "INSERT INTO s3_sources (id, name, bucket_name, bucket_path, region, access_key_id, \
         secret_key, created_at, updated_at) VALUES (7201, 'existing', 'bucket', '/', \
         'us-east-1', 'k', 's', now(), now())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT worker_credentials FROM s3_sources WHERE id = 7201".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(row.try_get::<String>("", "worker_credentials")?, "scoped");
    db.execute_unprepared(
        "UPDATE s3_sources SET worker_credentials = 'allow_full' WHERE id = 7201",
    )
    .await?;
    assert!(
        db.execute_unprepared("UPDATE s3_sources SET worker_credentials = 'full' WHERE id = 7201")
            .await
            .is_err(),
        "the CHECK must refuse anything but scoped or allow_full"
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns WHERE table_name = 's3_sources' \
             AND column_name = 'worker_credentials'"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "down must remove worker_credentials");
    let survivors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM s3_sources WHERE id = 7201".to_string(),
        ))
        .await?;
    assert_eq!(survivors.len(), 1, "down must keep the source");
    Ok(())
}

#[tokio::test]
async fn test_github_manifest_states_migration_is_single_use_and_reversible() -> anyhow::Result<()>
{
    if external_db_configured() {
        println!("Skipping manifest state migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping manifest state migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261107_000007_create_github_manifest_states";
    let steps = steps_back_to(target);

    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let table_exists = || {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.tables WHERE table_name = 'github_manifest_states'"
                .to_string(),
        ))
    };
    assert!(table_exists().await?.is_empty());
    let user = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO users (name, email, created_at, updated_at) \
             VALUES ('Manifest state user', 'manifest-state@example.test', now(), now()) \
             RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted user row");
    let user_id: i32 = user.try_get("", "id")?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(table_exists().await?.len(), 1, "the table exists after up");

    db.execute_unprepared(&format!(
        "INSERT INTO github_manifest_states (state_hash, user_id, expires_at) \
         VALUES ('pending', {user_id}, now() + interval '15 minutes')"
    ))
    .await?;
    // A state is unique: a second row cannot carry the same value.
    assert!(
        db.execute_unprepared(&format!(
            "INSERT INTO github_manifest_states (state_hash, user_id, expires_at) \
             VALUES ('pending', {user_id}, now() + interval '15 minutes')"
        ))
        .await
        .is_err(),
        "a duplicate state must be refused"
    );

    // Claiming a state deletes it as it is read: the first claim gets the
    // row and a second finds nothing, so one callback cannot be replayed.
    let claim = || {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "DELETE FROM github_manifest_states WHERE state_hash = 'pending' RETURNING user_id"
                .to_string(),
        ))
    };
    let first = claim().await?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].try_get::<i32>("", "user_id")?, user_id);
    assert!(claim().await?.is_empty(), "a state works only once");

    // Removing the operator removes their pending states.
    db.execute_unprepared(&format!(
        "INSERT INTO github_manifest_states (state_hash, user_id, expires_at) \
         VALUES ('orphan', {user_id}, now() + interval '15 minutes')"
    ))
    .await?;
    db.execute_unprepared(&format!("DELETE FROM users WHERE id = {user_id}"))
        .await?;
    let left = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM github_manifest_states".to_string(),
        ))
        .await?;
    assert!(left.is_empty(), "states follow their operator on delete");

    // The target is the last migration applied here (`up` above stopped at
    // it), so one step back reverts it and nothing else.
    Migrator::down(&db, Some(1)).await?;
    assert!(
        table_exists().await?.is_empty(),
        "the table is gone after down"
    );
    Migrator::up(&db, None).await?;
    assert_eq!(table_exists().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn test_sandbox_service_access_migration_constraints_and_downgrade() -> anyhow::Result<()> {
    let docker = match bollard::Docker::connect_with_defaults() {
        Ok(docker) => docker,
        Err(error) => {
            eprintln!("Skipping service access migration: Docker unavailable: {error}");
            return Ok(());
        }
    };
    if let Err(error) = docker.ping().await {
        eprintln!("Skipping service access migration: Docker unavailable: {error}");
        return Ok(());
    }
    let container = GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261108_000001_sandbox_service_access";
    // Invoke the migration directly as well: the ledger would skip a second up.
    let migrations = Migrator::migrations();
    let migration = migrations
        .iter()
        .find(|migration| migration.name() == name)
        .unwrap();
    let manager = SchemaManager::new(&db);
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    migration.down(&manager).await?;
    db.execute_unprepared("INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9201,'Access test','repo','owner','/','main','nodejs','access-test',now(),now()), (9202,'Other project','repo','owner','/','main','nodejs','other-access-test',now(),now())").await?;
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists(&db, "sandbox_access_services").await?);
    assert!(table_exists(&db, "sandbox_service_grants").await?);
    db.execute_unprepared("INSERT INTO sandbox_access_services (id,project_id,name,policy,max_ttl_seconds) VALUES ('svc_test',9201,'API','{}',900)").await?;
    for ttl in [0, 59, 86401] {
        assert!(db.execute_unprepared(&format!("INSERT INTO sandbox_access_services (id,project_id,name,policy,max_ttl_seconds) VALUES ('invalid',9201,'API','{{}}',{ttl})")).await.is_err());
    }
    db.execute_unprepared("INSERT INTO sandboxes (id,public_id,name,user_id,project_id) VALUES (9201,'sbx_access_test','access-test',NULL,9201)").await?;
    db.execute_unprepared("INSERT INTO sandbox_service_grants (id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at) VALUES ('grant_test',9201,'svc_test',9201,1,'{}',now()+interval '15 minutes')").await?;
    assert!(db.execute_unprepared("INSERT INTO sandbox_service_grants (id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at) VALUES ('cross-project',9202,'svc_test',9201,1,'{}',now()+interval '15 minutes')").await.is_err());
    assert!(db.execute_unprepared("INSERT INTO sandbox_service_grants (id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at) VALUES ('too-long',9201,'svc_test',9201,1,'{}',now()+interval '25 hours')").await.is_err());
    assert!(db.execute_unprepared("INSERT INTO sandbox_service_grants (id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at) VALUES ('already-expired',9201,'svc_test',9201,1,'{}',now()-interval '1 second')").await.is_err());
    // Reapplying DDL must preserve saved services and requests.
    migration.up(&manager).await?;
    for table in ["sandbox_access_services", "sandbox_service_grants"] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT count(*) AS count FROM {table}"),
            ))
            .await?
            .unwrap();
        assert_eq!(row.try_get::<i64>("", "count")?, 1, "{table}");
    }
    let error = roll_back_through(&db, name)
        .await
        .expect_err("populated tables must not be discarded");
    assert!(error
        .to_string()
        .contains("remove saved services and requests explicitly"));
    assert!(table_exists(&db, "sandbox_access_services").await?);
    // Project deletion owns the intent rows; no broker binding exists to orphan.
    db.execute_unprepared("DELETE FROM projects WHERE id IN (9201,9202)")
        .await?;
    roll_back_through(&db, name).await?;
    assert!(!table_exists(&db, "sandbox_access_services").await?);
    assert!(!table_exists(&db, "sandbox_service_grants").await?);
    migration.down(&manager).await?;
    // A partially removed schema is also safe to downgrade when empty.
    for missing in ["sandbox_service_grants", "sandbox_access_services"] {
        migration.up(&manager).await?;
        db.execute_unprepared(&format!("DROP TABLE {missing} CASCADE"))
            .await?;
        migration.down(&manager).await?;
        assert!(!table_exists(&db, "sandbox_access_services").await?);
        assert!(!table_exists(&db, "sandbox_service_grants").await?);
    }
    Migrator::up(&db, None).await?;
    assert!(table_exists(&db, "sandbox_access_services").await?);
    Ok(())
}

#[tokio::test]
async fn test_sandbox_access_delivery_survives_deletion_and_refuses_unsafe_downgrade(
) -> anyhow::Result<()> {
    use sea_orm::{EntityTrait, FromQueryResult, QuerySelect};
    use temps_entities::sandbox_access_delivery as delivery;
    // Project only this historical migration's columns, independently of
    // additive fields in the current entities.
    #[derive(FromQueryResult)]
    struct Runtime {
        id: sea_orm::prelude::Uuid,
        desired_version: i64,
        applied_version: i64,
        closed_at: Option<sea_orm::prelude::DateTimeWithTimeZone>,
        node_id: Option<i32>,
    }
    #[derive(FromQueryResult)]
    struct Delivery {
        runtime_id: sea_orm::prelude::Uuid,
        desired_version: i64,
        operation: delivery::DeliveryOperation,
        completed_at: Option<sea_orm::prelude::DateTimeWithTimeZone>,
    }
    let runtime_rows = || {
        Runtime::find_by_statement(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT id,desired_version,applied_version,closed_at,node_id FROM sandbox_access_runtimes",
    ))
    };
    let delivery_rows = || {
        delivery::Entity::find()
            .select_only()
            .columns([
                delivery::Column::RuntimeId,
                delivery::Column::DesiredVersion,
                delivery::Column::Operation,
                delivery::Column::CompletedAt,
            ])
            .into_model::<Delivery>()
    };
    let container = start_pg_container!("sandbox access durable delivery");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261109_000001_sandbox_access_delivery";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    let before = migrations.len() as u32 - steps_back_to(target);
    Migrator::up(&db, Some(before)).await?;
    migration.down(&manager).await?; // absence is safe
    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared("INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9301,'Delivery test','repo','owner','/','main','nodejs','delivery-test',now(),now()); INSERT INTO sandboxes (id,public_id,name,user_id,project_id) VALUES (9301,'sbx_delivery_test','delivery-test',NULL,9301)").await?;
    db.execute_unprepared("INSERT INTO sandbox_access_runtimes (id,project_id,sandbox_id,provider_identity) VALUES ('00000000-0000-4000-8000-000000000101',9301,9301,'container:test-generation')").await?;
    migration.up(&manager).await?; // preserves state, one retirement trigger
    let runtime = runtime_rows().one(&db).await?.unwrap();
    assert_eq!(runtime.desired_version, 0);
    assert_eq!(runtime.applied_version, 0);
    assert!(runtime.closed_at.is_none());
    assert!(runtime.node_id.is_none());
    assert!(db
        .execute_unprepared("UPDATE sandbox_access_runtimes SET applied_version=1")
        .await
        .is_err());
    assert!(db
        .execute_unprepared("UPDATE sandbox_access_runtimes SET desired_version=-1")
        .await
        .is_err());
    assert!(db.execute_unprepared("INSERT INTO sandbox_access_runtimes (id,project_id,sandbox_id,provider_identity) VALUES ('00000000-0000-4000-8000-000000000102',9301,9301,'duplicate')").await.is_err());
    assert!(migration
        .down(&manager)
        .await
        .unwrap_err()
        .to_string()
        .contains("runtime incarnations"));
    // Deletion and the retirement are one transaction, including rollback.
    let txn = db.begin().await?;
    txn.execute_unprepared("DELETE FROM sandbox_access_runtimes")
        .await?;
    assert_eq!(delivery_rows().all(&txn).await?.len(), 1);
    txn.rollback().await?;
    assert!(delivery_rows().all(&db).await?.is_empty());
    assert!(runtime_rows().one(&db).await?.is_some());
    // Cascade project deletion must leave enough information to cut the old
    // worker binding even though all project and sandbox rows are gone.
    db.execute_unprepared("DELETE FROM projects WHERE id=9301")
        .await?;
    assert!(runtime_rows().all(&db).await?.is_empty());
    let commands = delivery_rows().all(&db).await?;
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].runtime_id, runtime.id);
    assert_eq!(commands[0].operation, delivery::DeliveryOperation::Retire);
    assert_eq!(commands[0].desired_version, 0);
    assert!(commands[0].completed_at.is_none());
    assert!(db
        .execute_unprepared(
            "UPDATE sandbox_access_delivery SET claim_id='00000000-0000-4000-8000-000000000103'"
        )
        .await
        .is_err());
    assert!(db
        .execute_unprepared("UPDATE sandbox_access_delivery SET operation='activate'")
        .await
        .is_err());
    assert!(migration
        .down(&manager)
        .await
        .unwrap_err()
        .to_string()
        .contains("worker commands are pending"));
    db.execute_unprepared("UPDATE sandbox_access_delivery SET completed_at=now()")
        .await?;
    migration.down(&manager).await?;
    migration.down(&manager).await?;
    assert!(!table_exists(&db, "sandbox_access_delivery").await?);
    migration.up(&manager).await?;
    assert!(delivery_rows().all(&db).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn test_sandbox_access_authorities_preserve_registered_keys_on_reapply_and_downgrade(
) -> anyhow::Result<()> {
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("sandbox access worker authority");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261109_000002_sandbox_access_authorities";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    let before = migrations.len() as u32 - steps_back_to(target);
    Migrator::up(&db, Some(before)).await?;
    migration.down(&manager).await?;
    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared("INSERT INTO sandbox_access_authorities (id,sdk_node_id,seal_public_key,snapshot_key_encrypted,session_key_encrypted,ca_certificate,ca_key_encrypted) VALUES ('00000000-0000-4000-8000-000000000301','00000000-0000-4000-8000-000000000302',repeat('a',44),'encrypted-snapshot','encrypted-session','public-certificate','encrypted-ca')").await?;
    migration.up(&manager).await?;
    let row = db.query_one(Statement::from_string(DatabaseBackend::Postgres, "SELECT snapshot_key_encrypted,snapshot_version,closed_at IS NULL AS open FROM sandbox_access_authorities")).await?.unwrap();
    assert_eq!(
        row.try_get::<String>("", "snapshot_key_encrypted")?,
        "encrypted-snapshot"
    );
    assert_eq!(row.try_get::<i64>("", "snapshot_version")?, 0);
    assert!(row.try_get::<bool>("", "open")?);
    for invalid in [
        "UPDATE sandbox_access_authorities SET snapshot_version=-1",
        "UPDATE sandbox_access_authorities SET seal_public_key='short'",
        "UPDATE sandbox_access_authorities SET session_key_encrypted=''",
        "UPDATE sandbox_access_authorities SET id='00000000-0000-0000-0000-000000000000'",
    ] {
        assert!(db.execute_unprepared(invalid).await.is_err());
    }
    assert!(migration
        .down(&manager)
        .await
        .unwrap_err()
        .to_string()
        .contains("worker registrations exist"));
    db.execute_unprepared("DELETE FROM sandbox_access_authorities")
        .await?;
    migration.down(&manager).await?;
    migration.down(&manager).await?;
    assert!(!table_exists(&db, "sandbox_access_authorities").await?);
    migration.up(&manager).await?;
    assert!(table_exists(&db, "sandbox_access_authorities").await?);
    Ok(())
}

#[tokio::test]
async fn test_sandbox_access_authorization_fences_and_retirement_targets() -> anyhow::Result<()> {
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("sandbox access authorization fences");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261109_000003_sandbox_access_authorizations";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    Migrator::up(&db, Some(migrations.len() as u32 - steps_back_to(target))).await?;
    migration.down(&manager).await?;
    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared(r#"
INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9501,'Access','repo','owner','/','main','nodejs','access',now(),now());
INSERT INTO sandboxes (id,public_id,name,project_id) VALUES (9501,'sbx_access_one','one',9501),(9502,'sbx_access_two','two',9501);
INSERT INTO sandbox_access_authorities (id,sdk_node_id,seal_public_key,snapshot_key_encrypted,session_key_encrypted,ca_certificate,ca_key_encrypted) VALUES ('00000000-0000-4000-8000-000000000401','00000000-0000-4000-8000-000000000402',repeat('a',44),'encrypted-snapshot','encrypted-session','public-ca','encrypted-ca');
INSERT INTO sandbox_access_runtimes (id,project_id,sandbox_id,provider_identity,authority_id,provider_backend,provider_name) VALUES ('00000000-0000-4000-8000-000000000403',9501,9501,'immutable-container','00000000-0000-4000-8000-000000000401','docker','sandbox-one');
INSERT INTO sandbox_access_runtimes (id,project_id,sandbox_id,provider_identity) VALUES ('00000000-0000-4000-8000-000000000404',9501,9502,'legacy');
INSERT INTO sandbox_access_services (id,project_id,name,policy,max_ttl_seconds) VALUES ('service',9501,'API','{}',60);
INSERT INTO sandbox_service_grants (id,project_id,service_id,sandbox_id,service_version,policy_snapshot,expires_at) VALUES ('grant',9501,'service',9501,1,'{}',now()+interval '60 seconds');
"#).await?;
    migration.up(&manager).await?;
    assert!(db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT grant_id FROM sandbox_access_authorizations"
        ))
        .await?
        .is_none());
    // A same-project grant still cannot be associated with another sandbox.
    assert!(db.execute_unprepared("INSERT INTO sandbox_access_authorizations (grant_id,request_id,requested_ttl,runtime_id,project_id,sandbox_id) VALUES ('grant','00000000-0000-4000-8000-000000000405',60,'00000000-0000-4000-8000-000000000404',9501,9501)").await.is_err());
    db.execute_unprepared("INSERT INTO sandbox_access_authorizations (grant_id,request_id,requested_ttl,runtime_id,project_id,sandbox_id) VALUES ('grant','00000000-0000-4000-8000-000000000405',60,'00000000-0000-4000-8000-000000000403',9501,9501)").await?;
    let revision = || async {
        db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT desired_revision FROM sandbox_access_authorities",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "desired_revision")
        .unwrap()
    };
    assert_eq!(revision().await, 1);
    assert!(db
        .execute_unprepared("UPDATE sandbox_access_authorizations SET approved_at=now()")
        .await
        .is_err());
    db.execute_unprepared("UPDATE sandbox_access_services SET enabled=false,version=version+1")
        .await?;
    assert_eq!(revision().await, 2);
    db.execute_unprepared("UPDATE sandbox_service_grants SET revoked_at=now(),version=version+1")
        .await?;
    assert_eq!(revision().await, 3);
    assert!(migration
        .down(&manager)
        .await
        .unwrap_err()
        .to_string()
        .contains("live sandbox authorizations"));
    db.execute_unprepared("DELETE FROM projects WHERE id=9501")
        .await?;
    let retirement = db.query_one(Statement::from_string(DatabaseBackend::Postgres, "SELECT worker_boot_id::text AS worker_boot_id,provider_identity,provider_backend,provider_name FROM sandbox_access_delivery WHERE runtime_id='00000000-0000-4000-8000-000000000403'")).await?.unwrap();
    assert_eq!(
        retirement.try_get::<String>("", "provider_identity")?,
        "immutable-container"
    );
    assert_eq!(
        retirement.try_get::<String>("", "provider_backend")?,
        "docker"
    );
    assert_eq!(
        retirement.try_get::<String>("", "provider_name")?,
        "sandbox-one"
    );
    assert_eq!(
        retirement.try_get::<String>("", "worker_boot_id")?,
        "00000000-0000-4000-8000-000000000401"
    );
    assert!(revision().await > 3);
    assert!(migration
        .down(&manager)
        .await
        .unwrap_err()
        .to_string()
        .contains("pending worker retirements"));
    db.execute_unprepared("UPDATE sandbox_access_delivery SET completed_at=now()")
        .await?;
    migration.down(&manager).await?;
    migration.down(&manager).await?;
    migration.up(&manager).await?;
    assert!(db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT grant_id FROM sandbox_access_authorizations"
        ))
        .await?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn test_sandbox_access_reconciliation_wakes_changes_and_preserves_due_work(
) -> anyhow::Result<()> {
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("sandbox access reconciliation");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261109_000004_sandbox_access_reconciliation";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    Migrator::up(&db, Some(migrations.len() as u32 - steps_back_to(target))).await?;
    migration.down(&manager).await?;
    db.execute_unprepared(r#"
INSERT INTO users (id,name,email) VALUES (9901,'Test user','user@example.com');
INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9901,'Schedule','repo','owner','/','main','nodejs','schedule',now(),now());
INSERT INTO sandboxes (id,public_id,name,user_id,project_id,status,backend) VALUES (9901,'sbx_schedule','schedule',9901,9901,'running','docker');
INSERT INTO sandbox_access_authorities (id,sdk_node_id,seal_public_key,snapshot_key_encrypted,session_key_encrypted,ca_certificate,ca_key_encrypted) VALUES ('00000000-0000-4000-8000-000000000501','00000000-0000-4000-8000-000000000502',repeat('a',44),'encrypted-snapshot','encrypted-session','public-ca','encrypted-ca');
INSERT INTO sandbox_access_runtimes (id,project_id,sandbox_id,provider_identity,authority_id,provider_backend,provider_name) VALUES ('00000000-0000-4000-8000-000000000503',9901,9901,'container','00000000-0000-4000-8000-000000000501','docker','temps-sandbox-sbx_schedule');
"#).await?;
    Migrator::up(&db, Some(1)).await?;
    let due = || async {
        db.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT next_reconcile_at<=now() AS due FROM sandbox_access_authorities",
        ))
        .await?
        .unwrap()
        .try_get::<bool>("", "due")
    };
    assert!(due().await?);
    db.execute_unprepared(
        "UPDATE sandbox_access_authorities SET next_reconcile_at=now()+interval '10 seconds'",
    )
    .await?;
    migration.up(&manager).await?;
    assert!(!due().await?);
    db.execute_unprepared(
        "UPDATE sandbox_access_authorities SET snapshot_version=snapshot_version+1",
    )
    .await?;
    assert!(!due().await?);
    db.execute_unprepared(
        "UPDATE sandbox_access_authorities SET desired_revision=desired_revision+1",
    )
    .await?;
    assert!(due().await?);
    assert!(migration
        .down(&manager)
        .await
        .unwrap_err()
        .to_string()
        .contains("active incarnations"));
    db.execute_unprepared("UPDATE sandbox_access_runtimes SET closed_at=now()")
        .await?;
    migration.down(&manager).await?;
    migration.down(&manager).await?;
    migration.up(&manager).await?;
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT next_reconcile_at IS NULL AS inactive FROM sandbox_access_authorities",
        ))
        .await?
        .unwrap();
    assert!(row.try_get::<bool>("", "inactive")?);
    Ok(())
}

#[tokio::test]
async fn test_sandbox_access_receipts_default_unknown_and_round_trip() -> anyhow::Result<()> {
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("sandbox access receipts");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261109_000005_sandbox_access_receipts";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    Migrator::up(&db, Some(migrations.len() as u32 - steps_back_to(target))).await?;
    db.execute_unprepared(r#"
INSERT INTO users (id,name,email) VALUES (9901,'Test user','user@example.com');
INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9901,'Receipts','repo','owner','/','main','nodejs','receipts',now(),now());
INSERT INTO sandboxes (id,public_id,name,user_id,project_id,status,backend) VALUES (9901,'sbx_receipts','receipts',9901,9901,'running','docker');
INSERT INTO sandbox_access_runtimes (id,project_id,sandbox_id,provider_identity) VALUES ('00000000-0000-4000-8000-000000000601',9901,9901,'container');
"#).await?;
    migration.up(&manager).await?;
    migration.up(&manager).await?;
    let row=db.query_one(Statement::from_string(DatabaseBackend::Postgres,"SELECT applied_revision IS NULL AND cardinality(applied_grant_ids)=0 AS unknown FROM sandbox_access_runtimes")).await?.unwrap();
    assert!(row.try_get::<bool>("", "unknown")?);
    assert!(db.execute_unprepared("UPDATE sandbox_access_runtimes SET applied_grant_ids=array_fill('grant'::text,ARRAY[17])").await.is_err());
    db.execute_unprepared("UPDATE sandbox_access_runtimes SET applied_revision=3,applied_grant_ids=ARRAY['grant_test']").await?;
    migration.down(&manager).await?;
    migration.down(&manager).await?;
    migration.up(&manager).await?;
    let row=db.query_one(Statement::from_string(DatabaseBackend::Postgres,"SELECT applied_revision IS NULL AND cardinality(applied_grant_ids)=0 AS unknown FROM sandbox_access_runtimes")).await?.unwrap();
    assert!(row.try_get::<bool>("", "unknown")?);
    Ok(())
}

#[tokio::test]
async fn plugin_ai_tools_default_off_and_reversible() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping plugin AI tools migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping plugin AI tools migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261108_000001_external_plugin_ai_tools";
    Migrator::up(
        &db,
        Some(Migrator::migrations().len() as u32 - steps_back_to(target)),
    )
    .await?;
    db.execute_unprepared("INSERT INTO external_plugin_actors(id,plugin_name,binary_sha256,source_identity,active) VALUES ('00000000-0000-4000-8000-000000000001','reports','fixture','fixture',true)").await?;
    Migrator::up(&db, None).await?;
    let migration = Migrator::migrations()
        .into_iter()
        .find(|migration| migration.name() == target)
        .unwrap();
    migration.up(&SchemaManager::new(&db)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT ai_tools_enabled FROM external_plugin_actors WHERE plugin_name='reports'",
        ))
        .await?
        .unwrap();
    assert!(!row.try_get::<bool>("", "ai_tools_enabled")?);
    db.execute_unprepared(
        "UPDATE external_plugin_actors SET ai_tools_enabled=true WHERE plugin_name='reports'",
    )
    .await?;
    let approval_columns = db.query_all(sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres, "SELECT column_name FROM information_schema.columns WHERE table_name='ai_pending_actions' AND column_name='plugin_revision' AND is_nullable='YES'")).await?;
    assert_eq!(approval_columns.len(), 1);
    roll_back_through(&db, target).await?;
    migration.down(&SchemaManager::new(&db)).await?;
    let approval_columns = db.query_all(sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres, "SELECT column_name FROM information_schema.columns WHERE table_name='ai_pending_actions' AND column_name='plugin_revision'")).await?;
    assert!(approval_columns.is_empty());
    let rows = db.query_all(sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres,"SELECT column_name FROM information_schema.columns WHERE table_name='external_plugin_actors' AND column_name='ai_tools_enabled'")).await?;
    assert!(rows.is_empty());
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM external_plugin_actors WHERE plugin_name='reports'",
        ))
        .await?;
    assert_eq!(rows.len(), 1);
    Ok(())
}

/// A plugin installed before the upgrade keeps running as a process, a plugin
/// installed afterwards is sandboxed in a container by default, and `down`
/// removes the column without touching the actors.
#[tokio::test]
async fn plugin_isolation_keeps_installed_plugins_as_processes_and_is_reversible(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping plugin isolation migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping plugin isolation migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    async fn isolation_of(db: &sea_orm::DatabaseConnection, name: &str) -> anyhow::Result<String> {
        let row = db
            .query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT isolation FROM external_plugin_actors WHERE plugin_name=$1",
                [name.into()],
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("no actor named {name}"))?;
        Ok(row.try_get::<String>("", "isolation")?)
    }

    let target = "m20261127_000002_external_plugin_isolation";
    Migrator::up(
        &db,
        Some(Migrator::migrations().len() as u32 - steps_back_to(target)),
    )
    .await?;
    db.execute_unprepared("INSERT INTO external_plugin_actors(id,plugin_name,binary_sha256,source_identity,active) VALUES ('00000000-0000-4000-8000-000000000001','installed','fixture','fixture',true)").await?;
    Migrator::up(&db, None).await?;
    let migration = Migrator::migrations()
        .into_iter()
        .find(|migration| migration.name() == target)
        .unwrap();
    // Applying it again must change nothing: every statement is idempotent.
    migration.up(&SchemaManager::new(&db)).await?;

    assert_eq!(isolation_of(&db, "installed").await?, "process");
    db.execute_unprepared("INSERT INTO external_plugin_actors(id,plugin_name,binary_sha256,source_identity,active) VALUES ('00000000-0000-4000-8000-000000000002','fresh','fixture','fixture',true)").await?;
    assert_eq!(isolation_of(&db, "fresh").await?, "container");
    assert!(
        db.execute_unprepared(
            "UPDATE external_plugin_actors SET isolation='vm' WHERE plugin_name='fresh'"
        )
        .await
        .is_err(),
        "only the two known isolation values can be stored"
    );

    roll_back_through(&db, target).await?;
    migration.down(&SchemaManager::new(&db)).await?;
    let columns = db.query_all(sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres,"SELECT column_name FROM information_schema.columns WHERE table_name='external_plugin_actors' AND column_name='isolation'")).await?;
    assert!(columns.is_empty());
    let actors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM external_plugin_actors",
        ))
        .await?;
    assert_eq!(actors.len(), 2, "rolling back keeps both actors");
    Ok(())
}

/// ADR 062: only a brand-new database gets a random VXLAN network ID. An
/// install that already ran (it has a user or a node) keeps 42, so no running
/// cluster's network changes on upgrade, and `down` puts the cluster back on
/// 42, which binaries older than this assume for every agent.
#[tokio::test]
async fn test_cluster_vxlan_network_id_only_moves_a_new_database() -> anyhow::Result<()> {
    const TARGET: &str = "m20261110_000003_cluster_vxlan_network_id";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping cluster VXLAN network ID migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let steps = steps_back_to(TARGET);
    let before = Migrator::migrations().len() as u32 - steps;
    Migrator::up(&db, Some(before)).await?;

    async fn vni(db: &DatabaseConnection) -> anyhow::Result<i32> {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT vxlan_vni FROM network_config WHERE id = 1".to_string(),
            ))
            .await?
            .expect("network_config row");
        Ok(row.try_get("", "vxlan_vni")?)
    }
    async fn has_column(db: &DatabaseConnection) -> anyhow::Result<bool> {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                 WHERE table_name = 'nodes' AND column_name = 'overlay_vxlan_vni') AS present"
                    .to_string(),
            ))
            .await?
            .expect("exists row");
        Ok(row.try_get("", "present")?)
    }
    assert_eq!(vni(&db).await?, 42, "seeded before this migration");

    // An install that already ran, with no worker yet: keeps 42.
    db.execute_unprepared(
        "INSERT INTO users (name, email, created_at, updated_at) \
         VALUES ('Existing admin', 'admin@example.test', now(), now())",
    )
    .await?;
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        vni(&db).await?,
        42,
        "an existing install keeps network ID 42"
    );
    assert!(has_column(&db).await?);

    // An install with a worker and no user row (say, users purged): keeps 42.
    Migrator::down(&db, Some(1)).await?;
    db.execute_unprepared("DELETE FROM users").await?;
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, labels, capacity) \
         VALUES ('worker-1', 'h1', '127.0.0.1', '10.0.0.1', 'worker', 'online', '{}', '{}')",
    )
    .await?;
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        vni(&db).await?,
        42,
        "a cluster with a node keeps network ID 42"
    );

    // A database nothing ran on yet: a random ID, never 42.
    Migrator::down(&db, Some(1)).await?;
    db.execute_unprepared("DELETE FROM nodes").await?;
    Migrator::up(&db, Some(1)).await?;
    let fresh = vni(&db).await?;
    assert!(
        (4096..=0x00FF_FFFF).contains(&fresh),
        "a new database gets a random network ID, got {fresh}"
    );

    // The checks keep both columns within 24 bits.
    for bad in ["0", "16777216"] {
        assert!(
            db.execute_unprepared(&format!(
                "UPDATE network_config SET vxlan_vni = {bad} WHERE id = 1"
            ))
            .await
            .is_err(),
            "network_config.vxlan_vni = {bad} must be rejected"
        );
        assert!(
            db.execute_unprepared(&format!(
                "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
                 labels, capacity, overlay_vxlan_vni) \
                 VALUES ('bad-{bad}', 'h-{bad}', '127.0.0.9', '10.0.0.9', 'worker', 'online', \
                 '{{}}', '{{}}', {bad})"
            ))
            .await
            .is_err(),
            "nodes.overlay_vxlan_vni = {bad} must be rejected"
        );
    }

    // Down: the column goes and the cluster is back on 42.
    Migrator::down(&db, Some(1)).await?;
    assert_eq!(vni(&db).await?, 42);
    assert!(!has_column(&db).await?);
    Ok(())
}

#[tokio::test]
async fn terminal_approval_scheduling_preserves_history_and_guards_downgrade() -> anyhow::Result<()>
{
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("terminal approval scheduling");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261109_000009_terminal_service_approval_scheduling";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    Migrator::up(&db, Some(migrations.len() as u32 - steps_back_to(target))).await?;
    db.execute_unprepared(r#"
INSERT INTO users(id,name,email) VALUES(9901,'Test user','user@example.com');
INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES(9901,'Schedule','repo','owner','/','main','nodejs','schedule',now(),now());
INSERT INTO sandboxes(id,public_id,name,user_id,project_id,status,backend) VALUES(9901,'sbx_schedule','schedule',9901,9901,'running','docker');
INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds) VALUES('svc_schedule',9901,'Schedule','{}',60);
INSERT INTO sandbox_service_assignments(id,project_id,sandbox_id,service_id,service_version,approved_by,approved_at,expires_at) VALUES('access_schedule',9901,9901,'svc_schedule',1,9901,now()-interval '2 minutes',now()-interval '1 minute');
"#).await?;
    migration.up(&manager).await?;
    migration.up(&manager).await?;
    let row=db.query_one(Statement::from_string(DatabaseBackend::Postgres,"SELECT next_reconcile_at IS NOT NULL AS scheduled FROM sandbox_service_assignments WHERE id='access_schedule'")).await?.unwrap();
    assert!(row.try_get::<bool>("", "scheduled")?);
    db.execute_unprepared(
        "UPDATE sandbox_service_assignments SET next_reconcile_at=NULL WHERE id='access_schedule'",
    )
    .await?;
    let error = migration.down(&manager).await.unwrap_err();
    assert!(error
        .to_string()
        .contains("terminal approvals have no next check"));
    let row=db.query_one(Statement::from_string(DatabaseBackend::Postgres,"SELECT approved_at IS NOT NULL AND revoked_at IS NULL AND expires_at<now() AND next_reconcile_at IS NULL AS retained FROM sandbox_service_assignments WHERE id='access_schedule'")).await?.unwrap();
    assert!(row.try_get::<bool>("", "retained")?);
    db.execute_unprepared("DELETE FROM sandbox_service_assignments WHERE id='access_schedule'")
        .await?;
    migration.down(&manager).await?;
    migration.up(&manager).await?;
    Ok(())
}

/// ADR-094: the last Cloud session confirmation is a nullable column on
/// `oidc_providers`. Existing providers start with none on record, and down
/// removes it without touching the provider.
#[tokio::test]
async fn test_oidc_cloud_sessions_confirmed_at_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping Cloud session confirmation migration test: external database configured"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping Cloud session confirmation migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261110_000005_add_cloud_sessions_confirmed_at_to_oidc_providers";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared(
        "INSERT INTO oidc_providers (id, name, issuer_url, client_id, client_secret_encrypted, \
         managed_by_cloud) VALUES (7301, 'Temps Cloud', 'https://cloud.example.com', 'client', \
         'ciphertext', true)",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    async fn confirmed(db: &DatabaseConnection) -> anyhow::Result<bool> {
        Ok(db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT cloud_sessions_confirmed_at IS NOT NULL AS confirmed FROM oidc_providers \
                 WHERE id = 7301"
                    .to_string(),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("provider 7301 is gone"))?
            .try_get::<bool>("", "confirmed")?)
    }
    assert!(!confirmed(&db).await?, "no confirmation on record");
    db.execute_unprepared(
        "UPDATE oidc_providers SET cloud_sessions_confirmed_at = now() WHERE id = 7301",
    )
    .await?;
    assert!(confirmed(&db).await?);

    roll_back_through(&db, name).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns WHERE table_name = \
             'oidc_providers' AND column_name = 'cloud_sessions_confirmed_at'"
                .to_string(),
        ))
        .await?;
    assert!(
        columns.is_empty(),
        "down must remove cloud_sessions_confirmed_at"
    );
    let survivors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM oidc_providers WHERE id = 7301".to_string(),
        ))
        .await?;
    assert_eq!(survivors.len(), 1, "down must keep the provider");
    Ok(())
}

/// A restore on a worker node records `waiting_for_node` (the node is busy)
/// and `outcome_unknown` (the run holds its service while its node's outcome
/// cannot be established). Down maps them to the closest older phases and
/// restores the previous constraint.
#[tokio::test]
async fn test_restore_runs_worker_phases_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping restore run phase migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping restore run phase migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261111_000001_restore_runs_worker_phases";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    async fn phase_check(db: &DatabaseConnection) -> anyhow::Result<String> {
        Ok(db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT pg_get_constraintdef(oid) AS definition FROM pg_constraint WHERE conname \
                 = 'restore_runs_phase_check'"
                    .to_string(),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("restore_runs_phase_check is missing"))?
            .try_get::<String>("", "definition")?)
    }
    let previous = phase_check(&db).await?;
    assert!(!previous.contains("outcome_unknown"), "{previous}");

    Migrator::up(&db, Some(1)).await?;
    let applied = phase_check(&db).await?;
    for phase in ["waiting_for_node", "outcome_unknown", "download", "verify"] {
        assert!(
            applied.contains(&format!("'{phase}'")),
            "{phase}: {applied}"
        );
    }

    roll_back_through(&db, name).await?;
    assert_eq!(
        phase_check(&db).await?,
        previous,
        "down restores the constraint"
    );
    Ok(())
}

/// ADR 093: existing services get no TLS row (which means `off`), the mode and
/// "all certificate columns or none" are enforced by the database, rows go
/// with their service, the CA purpose is unique, and `down` removes both
/// tables.
#[tokio::test]
async fn test_managed_service_tls_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_managed_service_tls_migration_up_and_down: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "⏭️  Skipping test_managed_service_tls_migration_up_and_down: Docker unavailable ({error})"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261110_000001_managed_service_tls";
    let before = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not found in Migrator"));
    Migrator::up(&db, Some(before as u32)).await?;
    // A service that exists before the migration.
    db.execute_unprepared(
        "INSERT INTO external_services (name, service_type, status, created_at, updated_at) \
         VALUES ('existing-db', 'postgres', 'running', now(), now())",
    )
    .await?;
    assert!(!table_exists(&db, "external_service_tls").await?);

    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists(&db, "external_service_tls").await?);
    assert!(table_exists(&db, "managed_service_certificate_authorities").await?);

    // No backfill: the existing service has no row, which means `off`.
    let rows = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM external_service_tls".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(rows.try_get::<i32>("", "count")?, 0);

    // A row created without a mode is `off`.
    db.execute_unprepared(
        "INSERT INTO external_service_tls (service_id) \
         SELECT id FROM external_services WHERE name = 'existing-db'",
    )
    .await?;
    let mode = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT mode FROM external_service_tls".to_string(),
        ))
        .await?
        .expect("mode row");
    assert_eq!(mode.try_get::<String>("", "mode")?, "off");

    // Unknown modes and half-written certificates are refused.
    assert!(db
        .execute_unprepared("UPDATE external_service_tls SET mode = 'sometimes'")
        .await
        .is_err());
    assert!(db
        .execute_unprepared("UPDATE external_service_tls SET certificate_pem = 'cert'")
        .await
        .is_err());

    // One CA per purpose.
    let ca = "INSERT INTO managed_service_certificate_authorities \
              (purpose, certificate_pem, private_key_encrypted, fingerprint_sha256, not_before, not_after) \
              VALUES ('managed-services', 'c', 'k', 'f', now(), now() + interval '1 day')";
    db.execute_unprepared(ca).await?;
    assert!(db.execute_unprepared(ca).await.is_err());

    // A service's TLS row goes with it.
    db.execute_unprepared("DELETE FROM external_services WHERE name = 'existing-db'")
        .await?;
    let rows = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM external_service_tls".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(rows.try_get::<i32>("", "count")?, 0);

    roll_back_through(&db, target).await?;
    assert!(!table_exists(&db, "external_service_tls").await?);
    assert!(!table_exists(&db, "managed_service_certificate_authorities").await?);
    Ok(())
}

/// A restore run records, encrypted, the login its restored data answers to
/// (`restored_login_encrypted`), so a worker restore resumed after a restart
/// patches its target to that login. Existing runs read NULL; down drops it.
#[tokio::test]
async fn test_restore_runs_restored_login_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping restored login migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping restored login migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261111_000002_restore_runs_restored_login";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    async fn has_column(db: &DatabaseConnection) -> anyhow::Result<bool> {
        Ok(db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT 1 AS present FROM information_schema.columns WHERE table_name = \
                 'restore_runs' AND column_name = 'restored_login_encrypted'"
                    .to_string(),
            ))
            .await?
            .is_some())
    }
    assert!(!has_column(&db).await?, "absent before the migration");

    Migrator::up(&db, Some(1)).await?;
    assert!(has_column(&db).await?, "added by the migration");

    roll_back_through(&db, name).await?;
    assert!(!has_column(&db).await?, "dropped by down");
    Ok(())
}

/// A restore run records which databases and login roles it brought back
/// (`restored_inventory`), so the service page can show a linked project
/// whose database the backup does not have. Existing runs read NULL; down
/// drops it.
#[tokio::test]
async fn test_restore_runs_restored_inventory_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping restored inventory migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping restored inventory migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261126_000001_restore_runs_restored_inventory";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    async fn column_type(db: &DatabaseConnection) -> anyhow::Result<Option<String>> {
        Ok(db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT data_type FROM information_schema.columns WHERE table_name = \
                 'restore_runs' AND column_name = 'restored_inventory'"
                    .to_string(),
            ))
            .await?
            .map(|row| row.try_get::<String>("", "data_type"))
            .transpose()?)
    }
    assert_eq!(column_type(&db).await?, None, "absent before the migration");

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        column_type(&db).await?.as_deref(),
        Some("jsonb"),
        "added by the migration"
    );

    roll_back_through(&db, name).await?;
    assert_eq!(column_type(&db).await?, None, "dropped by down");
    Ok(())
}

/// ADR-105 D7: the alias owner kind is accepted by both constraints after the
/// migration, refused before it, and `down` removes the aliases' rows and
/// restores the constraints; an environment's own name is untouched.
#[tokio::test]
async fn test_dns_environment_subdomain_alias_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping subdomain alias migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping subdomain alias migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261113_000015_dns_environment_subdomain_alias";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    let claim = |fqdn: &str, kind: &str| {
        format!(
            "INSERT INTO dns_name_claims (fqdn, owner_kind, owner_id) VALUES ('{fqdn}', '{kind}', 7)"
        )
    };
    let record = |fqdn: &str, kind: &str| {
        format!(
            "INSERT INTO service_endpoints (fqdn, record_type, target_ip, target_port, ttl, \
             owner_kind, owner_id, generation, created_at, updated_at) \
             VALUES ('{fqdn}', 'A', '172.20.0.1', 80, 10, '{kind}', 7, 1, now(), now())"
        )
    };
    assert!(db
        .execute_unprepared(&claim(
            "shop-production.temps.local",
            "environment_subdomain"
        ))
        .await
        .is_err());
    assert!(db
        .execute_unprepared(&record(
            "shop-production.temps.local",
            "environment_subdomain"
        ))
        .await
        .is_err());

    Migrator::up(&db, Some(1)).await?;
    for statement in [
        claim("production.shop.temps.local", "environment"),
        record("production.shop.temps.local", "environment"),
        claim("shop-production.temps.local", "environment_subdomain"),
        record("shop-production.temps.local", "environment_subdomain"),
    ] {
        db.execute_unprepared(&statement).await?;
    }
    assert!(
        db.execute_unprepared(&claim("x.temps.local", "bogus"))
            .await
            .is_err(),
        "the owner kinds stay a closed set"
    );

    roll_back_through(&db, name).await?;
    let count = |table: &'static str, kind: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT count(*) AS n FROM {table} WHERE owner_kind = '{kind}'"),
            ))
            .await?
            .expect("count row")
            .try_get::<i64>("", "n")
            .map_err(anyhow::Error::from)
        }
    };
    assert_eq!(count("dns_name_claims", "environment_subdomain").await?, 0);
    assert_eq!(
        count("service_endpoints", "environment_subdomain").await?,
        0
    );
    assert_eq!(count("dns_name_claims", "environment").await?, 1);
    assert_eq!(count("service_endpoints", "environment").await?, 1);
    assert!(db
        .execute_unprepared(&claim("shop-staging.temps.local", "environment_subdomain"))
        .await
        .is_err());
    Ok(())
}

/// The image ownership identity table is single-row and refuses an empty ID;
/// no row exists until the first build creates one; down drops it.
#[tokio::test]
async fn test_image_ownership_identity_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping image ownership identity migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping image ownership identity migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261112_000001_create_image_ownership_identity";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    async fn table_exists(db: &DatabaseConnection) -> anyhow::Result<bool> {
        Ok(db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT to_regclass('public.image_ownership_identity') IS NOT NULL AS present"
                    .to_string(),
            ))
            .await?
            .expect("one row")
            .try_get::<bool>("", "present")?)
    }
    assert!(!table_exists(&db).await?, "absent before the migration");

    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists(&db).await?, "created by the migration");
    let rows = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::bigint AS n FROM image_ownership_identity".to_string(),
        ))
        .await?
        .expect("one row")
        .try_get::<i64>("", "n")?;
    assert_eq!(rows, 0, "the migration generates no per-install state");
    db.execute_unprepared(
        "INSERT INTO image_ownership_identity (id, instance_id) VALUES (1, 'install-a')",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "INSERT INTO image_ownership_identity (id, instance_id) VALUES (2, 'install-b')",
        )
        .await
        .is_err(),
        "a second row is refused"
    );
    db.execute_unprepared("DELETE FROM image_ownership_identity")
        .await?;
    assert!(
        db.execute_unprepared(
            "INSERT INTO image_ownership_identity (id, instance_id) VALUES (1, '')",
        )
        .await
        .is_err(),
        "an empty install ID is refused"
    );

    roll_back_through(&db, name).await?;
    assert!(!table_exists(&db).await?, "dropped by down");
    Ok(())
}

/// Deleting a project row records its ID for the sweep of its leftover
/// images, in the same statement, whatever deleted it; deleting a project
/// with a reused ID again starts its record over; down removes the trigger
/// and the table and leaves project deletion working.
#[tokio::test]
async fn test_deleted_project_images_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping deleted project images migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping deleted project images migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261113_000001_record_deleted_project_images";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    let insert_project = |id: i32| {
        format!(
            "INSERT INTO projects(id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) \
             VALUES({id},'Doomed {id}','repo','owner','/','main','nodejs','doomed-{id}',now(),now())"
        )
    };
    async fn recorded(db: &DatabaseConnection) -> anyhow::Result<Vec<(i32, bool)>> {
        let rows = db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT project_id, checked_at IS NOT NULL AS checked \
                 FROM deleted_project_images ORDER BY project_id"
                    .to_string(),
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<i32>("", "project_id")?,
                    row.try_get::<bool>("", "checked")?,
                ))
            })
            .collect()
    }
    async fn table_exists(db: &DatabaseConnection) -> anyhow::Result<bool> {
        Ok(db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT to_regclass('public.deleted_project_images') IS NOT NULL AS present"
                    .to_string(),
            ))
            .await?
            .expect("one row")
            .try_get::<bool>("", "present")?)
    }
    // A project deleted before the migration leaves no record: its images
    // were never labelled with an owner.
    db.execute_unprepared(&insert_project(9801)).await?;
    db.execute_unprepared("DELETE FROM projects WHERE id = 9801")
        .await?;
    assert!(!table_exists(&db).await?, "absent before the migration");

    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists(&db).await?, "created by the migration");
    assert!(recorded(&db).await?.is_empty(), "no backfill");
    db.execute_unprepared(&insert_project(9802)).await?;
    db.execute_unprepared(&insert_project(9803)).await?;
    db.execute_unprepared("DELETE FROM projects WHERE id IN (9802, 9803)")
        .await?;
    assert_eq!(recorded(&db).await?, [(9802, false), (9803, false)]);
    // A deletion rolled back records nothing.
    db.execute_unprepared(&insert_project(9804)).await?;
    db.execute_unprepared("BEGIN; DELETE FROM projects WHERE id = 9804; ROLLBACK;")
        .await?;
    assert_eq!(recorded(&db).await?, [(9802, false), (9803, false)]);
    // The sweep checked 9802; the ID is reused (a restored backup) and
    // deleted again: its record starts over.
    db.execute_unprepared(
        "UPDATE deleted_project_images SET checked_at = now() WHERE project_id = 9802",
    )
    .await?;
    db.execute_unprepared(&insert_project(9802)).await?;
    db.execute_unprepared("DELETE FROM projects WHERE id = 9802")
        .await?;
    assert_eq!(recorded(&db).await?, [(9802, false), (9803, false)]);

    roll_back_through(&db, name).await?;
    assert!(!table_exists(&db).await?, "dropped by down");
    db.execute_unprepared("DELETE FROM projects WHERE id = 9804")
        .await?;
    Ok(())
}

/// ADR-106: the workflow tables apply to an existing database, enforce the
/// journal's idempotency key and the run's idempotency key, cascade with
/// their project, and roll back only when no run or event would be lost.
#[tokio::test]
async fn test_workflow_tables_up_down_and_refusal_with_live_runs() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping workflow tables migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261113_000001_create_workflow_tables";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;

    async fn table_count(db: &DatabaseConnection) -> anyhow::Result<i64> {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT count(*)::BIGINT AS n FROM information_schema.tables \
                 WHERE table_schema = current_schema() AND table_name IN ( \
                 'workflow_runs', 'workflow_steps', 'workflow_events', \
                 'workflow_environment_settings', 'workflow_credentials')"
                    .to_string(),
            ))
            .await?
            .expect("count returns a row");
        Ok(row.try_get::<i64>("", "n")?)
    }
    assert_eq!(table_count(&db).await?, 0, "absent before the migration");

    // An existing project and environment, created before the migration.
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug) \
         VALUES ('Workflows', '', '', '.', 'main', 'dockerfile', now(), now(), 'workflows-test')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'workflows-test-production', 'workflows.test', '[]', now(), now(), id \
         FROM projects WHERE slug = 'workflows-test'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(table_count(&db).await?, 5, "created by the migration");

    let insert_run = |id: &str, key: &str| {
        format!(
            "INSERT INTO workflow_runs (id, project_id, environment_id, workflow_name, status, idempotency_key, due_at) \
             SELECT '{id}', e.project_id, e.id, 'onboarding', 'queued', '{key}', now() \
             FROM environments e JOIN projects p ON p.id = e.project_id WHERE p.slug = 'workflows-test'"
        )
    };
    db.execute_unprepared(&insert_run("00000000-0000-4000-8000-000000000001", "k1"))
        .await?;
    // The same idempotency key in the same environment and workflow is refused.
    assert!(db
        .execute_unprepared(&insert_run("00000000-0000-4000-8000-000000000002", "k1"))
        .await
        .is_err());
    db.execute_unprepared(
        "INSERT INTO workflow_steps (run_id, sequence, name, kind, status, lease_token) \
         VALUES ('00000000-0000-4000-8000-000000000001', 0, 'charge', 'step', 'completed', 1)",
    )
    .await?;
    // One entry per (run, sequence): the journal's idempotency key.
    assert!(db
        .execute_unprepared(
            "INSERT INTO workflow_steps (run_id, sequence, name, kind, status, lease_token) \
             VALUES ('00000000-0000-4000-8000-000000000001', 0, 'charge', 'step', 'completed', 2)",
        )
        .await
        .is_err());
    // An unknown status is rejected by the CHECK constraint.
    assert!(db
        .execute_unprepared(
            "UPDATE workflow_runs SET status = 'paused' \
             WHERE id = '00000000-0000-4000-8000-000000000001'",
        )
        .await
        .is_err());

    // A live run blocks the rollback, and the tables survive the attempt.
    // Only the target was applied (`up(Some(1))`), so one step reverts it.
    let refused = Migrator::down(&db, Some(1)).await;
    assert!(refused.is_err(), "down must refuse while runs exist");
    assert_eq!(table_count(&db).await?, 5);

    // Deleting the project removes its runs and journal (ON DELETE CASCADE).
    db.execute_unprepared("DELETE FROM projects WHERE slug = 'workflows-test'")
        .await?;
    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT (SELECT count(*) FROM workflow_runs)::BIGINT + \
                    (SELECT count(*) FROM workflow_steps)::BIGINT AS n"
                .to_string(),
        ))
        .await?
        .expect("count returns a row");
    assert_eq!(remaining.try_get::<i64>("", "n")?, 0);

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(table_count(&db).await?, 0, "dropped by down");
    Ok(())
}

/// ADR-106 §9: workflow crons apply to an existing database with its `http`
/// crons untouched, the mode CHECK admits `workflow`, and the rollback
/// refuses while a live workflow cron exists.
#[tokio::test]
async fn test_workflow_crons_up_down_and_refusal_with_live_workflow_crons() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping workflow crons migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261113_000002_add_workflow_crons";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;

    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug) \
         VALUES ('Crons', '', '', '.', 'main', 'dockerfile', now(), now(), 'crons-test')",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'crons-test-production', 'crons.test', '[]', now(), now(), id \
         FROM projects WHERE slug = 'crons-test'",
    )
    .await?;
    let insert_cron = |path: &str, mode: &str, workflow: &str| {
        format!(
            "INSERT INTO crons (project_id, environment_id, path, schedule, created_at, updated_at, mode, workflow_name) \
             SELECT e.project_id, e.id, '{path}', '0 8 * * 1', now(), now(), '{mode}', {workflow} \
             FROM environments e JOIN projects p ON p.id = e.project_id WHERE p.slug = 'crons-test'"
        )
    };
    // An http cron from before: no workflow columns yet.
    db.execute_unprepared(
        "INSERT INTO crons (project_id, environment_id, path, schedule, created_at, updated_at) \
         SELECT e.project_id, e.id, '/api/cron', '* * * * *', now(), now() \
         FROM environments e JOIN projects p ON p.id = e.project_id WHERE p.slug = 'crons-test'",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            &insert_cron("workflow:early", "workflow", "NULL")
                .replace(", workflow_name", "")
                .replace(", NULL", "")
        )
        .await
        .is_err(),
        "the mode is refused before the migration"
    );

    Migrator::up(&db, Some(1)).await?;
    let http = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT mode, workflow_name FROM crons WHERE path = '/api/cron'".to_string(),
        ))
        .await?
        .expect("the http cron survives");
    assert_eq!(http.try_get::<String>("", "mode")?, "http");
    assert_eq!(http.try_get::<Option<String>>("", "workflow_name")?, None);
    db.execute_unprepared(&insert_cron("workflow:digest", "workflow", "'send-digest'"))
        .await?;
    assert!(
        db.execute_unprepared(&insert_cron("x", "bogus", "NULL"))
            .await
            .is_err(),
        "an unknown mode is still refused"
    );
    db.execute_unprepared(
        "INSERT INTO cron_executions (cron_id, executed_at, url, status_code, headers, response_time_ms, state, workflow_run_id) \
         SELECT id, now(), path, 0, '{}', 0, 'running', '00000000-0000-4000-8000-000000000001' \
         FROM crons WHERE path = 'workflow:digest'",
    )
    .await?;

    let refused = Migrator::down(&db, Some(1)).await;
    let message = refused
        .expect_err("down must refuse while a workflow cron is live")
        .to_string();
    assert!(message.contains("1 live cron"), "{message}");

    db.execute_unprepared("UPDATE crons SET deleted_at = now() WHERE path = 'workflow:digest'")
        .await?;
    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns \
             WHERE (table_name = 'crons' AND column_name IN ('workflow_name', 'workflow_input')) \
             OR (table_name = 'cron_executions' AND column_name = 'workflow_run_id')"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "dropped by down");
    assert!(
        db.execute_unprepared(
            &insert_cron("workflow:late", "workflow", "NULL")
                .replace(", workflow_name", "")
                .replace(", NULL", "")
        )
        .await
        .is_err(),
        "the mode is refused again after down"
    );

    Migrator::up(&db, None).await?;
    Ok(())
}

#[tokio::test]
async fn test_workflow_blob_cleanup_up_down_refuses_pending_work() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping workflow crons migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let name = "m20261114_000001_workflow_blob_cleanup";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared("INSERT INTO workflow_blob_cleanup(run_id,project_id,environment_id) VALUES(gen_random_uuid(),1,2)").await?;
    assert!(Migrator::down(&db, Some(1)).await.is_err());
    db.execute_unprepared("DELETE FROM workflow_blob_cleanup")
        .await?;
    Migrator::down(&db, Some(1)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Postgres,
            "SELECT to_regclass('workflow_blob_cleanup')::text AS name".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(row.try_get::<Option<String>>("", "name")?, None);
    Ok(())
}

#[tokio::test]
async fn test_prepared_child_inputs_up_down_refuses_pending_work() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping prepared child input migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let name = "m20261114_000002_track_prepared_child_inputs";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared("INSERT INTO workflow_prepared_child_inputs(run_id,project_id,environment_id) VALUES(gen_random_uuid(),1,2)").await?;
    assert!(Migrator::down(&db, Some(1)).await.is_err());
    db.execute_unprepared("DELETE FROM workflow_prepared_child_inputs")
        .await?;
    Migrator::down(&db, Some(1)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Postgres,
            "SELECT to_regclass('workflow_prepared_child_inputs')::text AS name".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(row.try_get::<Option<String>>("", "name")?, None);
    Ok(())
}

#[tokio::test]
async fn test_child_cleanup_cursor_up_down_preserves_prepared_inputs() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping prepared child input migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let name = "m20261114_000003_bound_child_cleanup_scan";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared("INSERT INTO workflow_prepared_child_inputs(run_id,project_id,environment_id) VALUES(gen_random_uuid(),1,2)").await?;
    Migrator::up(&db, Some(1)).await?;
    let cursor = db.query_one(sea_orm::Statement::from_string(sea_orm::DbBackend::Postgres,
        "SELECT last_run_id::text AS position FROM workflow_child_cleanup_cursor WHERE singleton".to_string())).await?.unwrap();
    assert_eq!(
        cursor.try_get::<String>("", "position")?,
        "00000000-0000-0000-0000-000000000000"
    );
    Migrator::down(&db, Some(1)).await?;
    let retained = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Postgres,
            "SELECT count(*) AS count FROM workflow_prepared_child_inputs".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(retained.try_get::<i64>("", "count")?, 1);
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Postgres,
            "SELECT to_regclass('workflow_child_cleanup_cursor')::text AS name".to_string(),
        ))
        .await?
        .unwrap();
    assert_eq!(row.try_get::<Option<String>>("", "name")?, None);
    Ok(())
}

/// A pristine database to run partial migrations against, and how to reach it.
///
/// Prefers a scratch database on the server named by `TEMPS_TEST_DATABASE_URL`
/// when one is configured — the tests that need partial migration control
/// used to skip outright in that setup, which silently left every upgrade-path
/// assertion unrun wherever Docker is not what provides the database. Falls
/// back to a container of its own.
struct ScratchDatabase {
    db: DatabaseConnection,
    /// Kept alive for the test's lifetime; dropping it stops the container.
    _container: Option<testcontainers::ContainerAsync<GenericImage>>,
    /// Present when the database lives on a server we do not own. Removing
    /// it is this guard's `Drop`, not a step of this struct's, so it happens
    /// even when `open` fails after creating it. Declared after `db` so the
    /// connection closes first.
    _external: Option<ScratchDatabaseName>,
}

/// A scratch database on a server we do not own, removed when this is
/// dropped.
///
/// Owning the removal here rather than in a method is what makes it happen on
/// every path: a `?` or a failed assertion in the test, a panic, and -- the
/// case a method cannot reach -- a failure between `CREATE DATABASE`
/// succeeding and `ScratchDatabase` being built. Repeated failing runs would
/// otherwise pile databases up on a shared server.
struct ScratchDatabaseName {
    admin_url: String,
    name: String,
}

impl Drop for ScratchDatabaseName {
    fn drop(&mut self) {
        // A dedicated thread with its own current-thread runtime and a fresh
        // connection, the shape `TestDatabase`'s own `Drop` uses: the pool
        // here belongs to the test's runtime, `block_in_place` panics on a
        // current-thread runtime, and a spawned task would race the
        // runtime's shutdown. `WITH (FORCE)` closes any session still on the
        // database, so nothing has to be disconnected first.
        let admin_url = std::mem::take(&mut self.admin_url);
        let name = std::mem::take(&mut self.name);
        let cleanup = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                eprintln!("leaked scratch database {name}: no runtime for cleanup");
                return;
            };
            runtime.block_on(async {
                match Database::connect(&admin_url).await {
                    Ok(admin) => {
                        if let Err(error) = admin
                            .execute_unprepared(&format!(
                                "DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"
                            ))
                            .await
                        {
                            eprintln!("leaked scratch database {name}: {error}");
                        }
                    }
                    Err(error) => eprintln!("leaked scratch database {name}: {error}"),
                }
            });
        });
        if cleanup.join().is_err() {
            eprintln!("scratch database cleanup thread panicked");
        }
    }
}

impl ScratchDatabase {
    /// `None` when neither an external server nor Docker is available, which
    /// the caller reports as a skip.
    async fn open(label: &str) -> anyhow::Result<Option<Self>> {
        if let Some(admin_url) = external_database_url() {
            let name = format!(
                "temps_mig_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default()
            );
            let admin = connect_with_retries(&admin_url).await?;
            // `CREATE DATABASE` copies a template and PostgreSQL serializes
            // that against any other create or drop on the server. These
            // tests run concurrently against one server, so a collision is
            // transient rather than a real failure: retry briefly before
            // giving up.
            let mut attempt: u64 = 1;
            loop {
                match admin
                    .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
                    .await
                {
                    Ok(_) => break,
                    Err(error) if attempt < 3 => {
                        eprintln!("retrying CREATE DATABASE {name} after: {error}");
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            // The database exists from here on, so hand it to its guard
            // before anything else that can fail: both `?`s below would
            // otherwise leave it behind, with no `ScratchDatabase` yet for a
            // `Drop` of its own to run on.
            let owned = ScratchDatabaseName {
                admin_url: admin_url.clone(),
                name: name.clone(),
            };
            let db = connect_with_retries(&replace_database(&admin_url, &name)).await?;
            // `TestDatabase` installs these for its own databases; a scratch
            // one needs them before the first migration asks for a `vector`
            // column or a hypertable.
            db.execute_unprepared(
                "CREATE EXTENSION IF NOT EXISTS timescaledb WITH SCHEMA public CASCADE; \
                 CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public CASCADE;",
            )
            .await?;
            return Ok(Some(Self {
                db,
                _container: None,
                _external: Some(owned),
            }));
        }

        let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
            .with_wait_for(postgres_ready_wait_for())
            .with_env_var("POSTGRES_DB", "postgres")
            .with_env_var("POSTGRES_USER", "postgres")
            .with_env_var("POSTGRES_PASSWORD", "postgres")
            .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
            .with_cmd(vec![
                "postgres",
                "-c",
                "timescaledb.max_background_workers=0",
            ])
            .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
            .with_test_labels()
            .start()
            .await
        {
            Ok(container) => container,
            Err(error) => {
                eprintln!("⏭️  Skipping {label}: Docker unavailable ({error})");
                return Ok(None);
            }
        };
        let port = container.get_host_port_ipv4(5432).await?;
        let db = connect_with_retries(&format!(
            "postgresql://postgres:postgres@localhost:{port}/postgres"
        ))
        .await?;
        Ok(Some(Self {
            db,
            _container: Some(container),
            _external: None,
        }))
    }
}

/// The guard removes its database when it drops, which is what makes
/// cleanup reach the paths a method cannot: a failed assertion, a panic, or a
/// failure between `CREATE DATABASE` and `ScratchDatabase` being built.
///
/// Only meaningful against an external server, since that is the only case
/// with a database to leak; it skips otherwise.
#[tokio::test]
async fn a_scratch_database_is_removed_when_its_guard_drops() -> anyhow::Result<()> {
    let Some(admin_url) = external_database_url() else {
        println!("⏭️  Skipping: no external database configured");
        return Ok(());
    };
    let admin = connect_with_retries(&admin_url).await?;
    let name = format!("temps_mig_guard_{}", std::process::id());
    admin
        .execute_unprepared(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
        .await?;
    admin
        .execute_unprepared(&format!("CREATE DATABASE \"{name}\""))
        .await?;

    assert!(
        database_exists(&admin, &name).await?,
        "the fixture database exists"
    );

    // Dropping the guard is the whole cleanup path -- no method is called.
    drop(ScratchDatabaseName {
        admin_url: admin_url.clone(),
        name: name.clone(),
    });

    assert!(
        !database_exists(&admin, &name).await?,
        "dropping the guard must remove {name}"
    );
    Ok(())
}

async fn database_exists(admin: &DatabaseConnection, name: &str) -> anyhow::Result<bool> {
    let row = admin
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1) AS present",
            [name.into()],
        ))
        .await?
        .expect("existence query returns a row");
    Ok(row.try_get::<bool>("", "present")?)
}

fn external_database_url() -> Option<String> {
    std::env::var("TEMPS_TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Swap the database name in a `postgresql://` URL, keeping everything else.
///
/// Only the path after the authority is replaced. A connection URI may carry
/// no database path at all, and `rsplit_once('/')` on such a URL splits
/// inside `://` and throws the credentials, host and port away -- so the
/// authority is located explicitly and the path appended or replaced after
/// it.
fn replace_database(url: &str, database: &str) -> String {
    let (head, query) = match url.split_once('?') {
        Some((head, query)) => (head, Some(query)),
        None => (url, None),
    };
    // Everything up to the end of the authority: the scheme separator, then
    // the first `/` after it (if any) begins the path.
    let authority_end = match head.find("://") {
        Some(scheme) => head[scheme + 3..]
            .find('/')
            .map(|slash| scheme + 3 + slash)
            .unwrap_or(head.len()),
        None => head.find('/').unwrap_or(head.len()),
    };
    let swapped = format!("{}/{database}", &head[..authority_end]);
    match query {
        Some(query) => format!("{swapped}?{query}"),
        None => swapped,
    }
}

#[test]
fn replace_database_keeps_the_authority_and_query() {
    // With a database path, the common case.
    assert_eq!(
        replace_database("postgresql://u:p@localhost:5432/testdb", "scratch"),
        "postgresql://u:p@localhost:5432/scratch"
    );
    // Without one, which a connection URI is allowed to omit. The
    // credentials, host and port must survive.
    assert_eq!(
        replace_database("postgresql://u:p@localhost:5432", "scratch"),
        "postgresql://u:p@localhost:5432/scratch"
    );
    assert_eq!(
        replace_database("postgresql://localhost", "scratch"),
        "postgresql://localhost/scratch"
    );
    // Query parameters are preserved either way.
    assert_eq!(
        replace_database(
            "postgresql://u:p@localhost:5432/testdb?sslmode=require",
            "scratch"
        ),
        "postgresql://u:p@localhost:5432/scratch?sslmode=require"
    );
    assert_eq!(
        replace_database("postgresql://u:p@localhost:5432?sslmode=require", "scratch"),
        "postgresql://u:p@localhost:5432/scratch?sslmode=require"
    );
    // A trailing slash is a path, so it is replaced rather than doubled.
    assert_eq!(
        replace_database("postgresql://localhost:5432/", "scratch"),
        "postgresql://localhost:5432/scratch"
    );
}

/// How many `Migrator::up` steps stop just before `name`.
fn steps_up_to(name: &str) -> u32 {
    let migrations = Migrator::migrations();
    migrations
        .iter()
        .position(|migration| migration.name() == name)
        .unwrap_or_else(|| {
            panic!(
                "migration `{name}` is not registered in `Migrator`; update this test's constant \
                 if it was renamed"
            )
        }) as u32
}

const LOGIN_THROTTLE_MIGRATION: &str = "m20261114_000004_login_throttle_guards";

/// The per-account login throttle arrives on a populated database — users
/// already signed up, already holding sessions — without touching any of it.
#[tokio::test]
async fn test_login_throttle_guards_migration_up_and_down() -> anyhow::Result<()> {
    let Some(scratch) =
        ScratchDatabase::open("test_login_throttle_guards_migration_up_and_down").await?
    else {
        return Ok(());
    };
    let db = &scratch.db;

    Migrator::up(db, Some(steps_up_to(LOGIN_THROTTLE_MIGRATION))).await?;
    assert!(!table_exists(db, "user_login_guards").await?);

    // An existing install: accounts and live sessions predate the upgrade.
    db.execute_unprepared(
        "INSERT INTO users (id, name, email, email_verified, mfa_enabled) \
         VALUES (9901, 'Existing', 'existing@example.com', TRUE, FALSE); \
         INSERT INTO sessions (user_id, session_token, expires_at, mfa_pending) \
         VALUES (9901, 'pre-upgrade-session', now() + interval '7 days', FALSE);",
    )
    .await?;

    Migrator::up(db, Some(1)).await?;
    assert!(table_exists(db, "user_login_guards").await?);

    // Nothing was migrated away: the account and its session are untouched,
    // so nobody is signed out by this upgrade.
    let survivors = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS sessions FROM sessions WHERE user_id = 9901".to_string(),
        ))
        .await?
        .expect("session count");
    assert_eq!(survivors.try_get::<i64>("", "sessions")?, 1);

    // An account with no recorded failures is not throttled: the table
    // starts empty and absence means "no failures".
    let guards = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS guards FROM user_login_guards".to_string(),
        ))
        .await?
        .expect("guard count");
    assert_eq!(guards.try_get::<i64>("", "guards")?, 0);

    // Deleting the account takes its throttle state with it.
    db.execute_unprepared(
        "INSERT INTO user_login_guards (user_id, failed_attempts, locked_until) \
         VALUES (9901, 4, now() + interval '1 minute')",
    )
    .await?;
    db.execute_unprepared("DELETE FROM users WHERE id = 9901")
        .await?;
    let orphans = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS guards FROM user_login_guards".to_string(),
        ))
        .await?
        .expect("guard count");
    assert_eq!(orphans.try_get::<i64>("", "guards")?, 0);

    roll_back_through(db, LOGIN_THROTTLE_MIGRATION).await?;
    assert!(!table_exists(db, "user_login_guards").await?);

    // `ScratchDatabase`'s `Drop` removes the database, on this path and
    // on every early return above it.
    Ok(())
}

const HASH_CREDENTIALS_MIGRATION: &str = "m20261114_000005_hash_credentials_at_rest";

/// Hashing credentials at rest arrives on a populated database: signed-in
/// users stay signed in, configured webhooks keep working, and only the
/// short-lived reset credentials are invalidated.
#[tokio::test]
async fn test_hash_credentials_at_rest_migration_up_and_down() -> anyhow::Result<()> {
    let Some(scratch) =
        ScratchDatabase::open("test_hash_credentials_at_rest_migration_up_and_down").await?
    else {
        return Ok(());
    };
    let db = &scratch.db;

    Migrator::up(db, Some(steps_up_to(HASH_CREDENTIALS_MIGRATION))).await?;

    // An install in use before the upgrade: a signed-in browser, an agent
    // whose webhook somebody already configured, and a reset email in flight.
    db.execute_unprepared(
        "INSERT INTO users (id, name, email, email_verified, mfa_enabled, \
                            password_reset_token, password_reset_expires) \
         VALUES (9911, 'Existing', 'existing@example.com', TRUE, FALSE, \
                 'email-reset:in-flight-token', now() + interval '1 hour'); \
         INSERT INTO sessions (user_id, session_token, expires_at, mfa_pending) \
         VALUES (9911, 'live-session-token', now() + interval '7 days', FALSE); \
         INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, \
                               preset, slug, created_at, updated_at) \
         VALUES (9911, 'Hashing', 'repo', 'owner', '/', 'main', 'nodejs', 'hashing', \
                 now(), now()); \
         INSERT INTO project_agents (project_id, slug, name, source, enabled, \
                                     trigger_config, ai_provider, webhook_id, webhook_token) \
         VALUES (9911, 'hooked', 'Hooked', 'dashboard', TRUE, '{\"webhook\": true}'::jsonb, \
                 'claude', 'abcdef0123456789', 'configured-webhook-token');",
    )
    .await?;

    Migrator::up(db, Some(1)).await?;

    // The session row survives, holding the digest of the token the cookie
    // still carries -- so nobody is signed out by the upgrade.
    let session = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS rows, \
                    count(*) FILTER ( \
                        WHERE session_token \
                            = encode(sha256(convert_to('live-session-token', 'UTF8')), 'hex') \
                    ) AS hashed \
             FROM sessions WHERE user_id = 9911"
                .to_string(),
        ))
        .await?
        .expect("session row");
    assert_eq!(session.try_get::<i64>("", "rows")?, 1);
    assert_eq!(session.try_get::<i64>("", "hashed")?, 1);

    // Same for the configured webhook: the caller's token keeps working.
    let agent = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT webhook_token FROM project_agents WHERE project_id = 9911".to_string(),
        ))
        .await?
        .expect("agent row");
    let stored: String = agent.try_get("", "webhook_token")?;
    assert_ne!(stored, "configured-webhook-token");
    assert_eq!(stored.len(), 64, "{stored}");
    assert!(
        stored
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "{stored}"
    );
    let expected = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT encode(sha256(convert_to('configured-webhook-token', 'UTF8')), 'hex') \
                    AS digest"
                .to_string(),
        ))
        .await?
        .expect("digest");
    // That this is also what `temps_core::crypto::sha256_hex` computes is
    // pinned where both halves are reachable: see
    // `the_stored_digest_is_what_the_database_computes` in temps-auth.
    assert_eq!(stored, expected.try_get::<String>("", "digest")?);

    // The in-flight reset credential is gone: single-use and short-lived, so
    // one more "forgot password" click is cheaper than carrying it over.
    let user = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT password_reset_token IS NULL AS token_cleared, \
                    password_reset_expires IS NULL AS expiry_cleared \
             FROM users WHERE id = 9911"
                .to_string(),
        ))
        .await?
        .expect("user row");
    assert!(user.try_get::<bool>("", "token_cleared")?);
    assert!(user.try_get::<bool>("", "expiry_cleared")?);

    // Rolling back cannot restore a token from a digest, so it revokes.
    roll_back_through(db, HASH_CREDENTIALS_MIGRATION).await?;
    let after_down = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT (SELECT count(*) FROM sessions) AS sessions, \
                    (SELECT count(*) FROM project_agents WHERE webhook_token IS NOT NULL) \
                        AS webhooks"
                .to_string(),
        ))
        .await?
        .expect("counts");
    assert_eq!(after_down.try_get::<i64>("", "sessions")?, 0);
    assert_eq!(after_down.try_get::<i64>("", "webhooks")?, 0);

    db.execute_unprepared("DELETE FROM users WHERE id = 9911")
        .await?;
    // `ScratchDatabase`'s `Drop` removes the database, on this path and
    // on every early return above it.
    Ok(())
}

async fn price_known_column(
    db: &DatabaseConnection,
) -> Result<Option<sea_orm::QueryResult>, sea_orm::DbErr> {
    db.query_one(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT is_nullable, column_default, data_type \
         FROM information_schema.columns \
         WHERE table_schema = 'public' \
           AND table_name = 'ai_usage_logs' \
           AND column_name = 'price_known'"
            .to_string(),
    ))
    .await
}

/// `ai_usage_logs.price_known` is added nullable with no default, so existing
/// rows read NULL (priced exactly when their cost is positive), and `down`
/// removes it without touching the rows.
#[tokio::test]
async fn test_ai_usage_logs_price_known_is_nullable_and_reversible() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261115_000001_ai_usage_logs_price_known";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping price_known migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    // An existing database with a usage row, one migration short.
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(
        price_known_column(&db).await?.is_none(),
        "column exists before the migration"
    );
    db.execute_unprepared(
        "INSERT INTO ai_usage_logs (provider, model, input_tokens, output_tokens, estimated_cost_microcents) \
         VALUES ('openai', 'gpt-4o', 1000, 100, 0)",
    )
    .await?;

    Migrator::up(&db, None).await?;
    let row = price_known_column(&db)
        .await?
        .expect("price_known exists after up");
    assert_eq!(row.try_get::<String>("", "is_nullable")?, "YES");
    assert_eq!(row.try_get::<Option<String>>("", "column_default")?, None);
    assert_eq!(row.try_get::<String>("", "data_type")?, "boolean");
    let existing = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM ai_usage_logs WHERE price_known IS NULL"
                .to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(existing.try_get::<i32>("", "count")?, 1);

    roll_back_through(&db, MIGRATION).await?;
    assert!(
        price_known_column(&db).await?.is_none(),
        "down leaves the column in place"
    );
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM ai_usage_logs".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

async fn domain_on_demand_streak_columns(
    db: &DatabaseConnection,
) -> Result<Vec<sea_orm::QueryResult>, sea_orm::DbErr> {
    db.query_all(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT column_name, is_nullable, column_default, data_type \
         FROM information_schema.columns \
         WHERE table_schema = 'public' \
           AND table_name = 'domains' \
           AND column_name IN ('on_demand_failure_streak', 'on_demand_last_failure_at') \
         ORDER BY column_name"
            .to_string(),
    ))
    .await
}

/// The on-demand failure streak is added `NOT NULL DEFAULT 0` with a nullable
/// failure time, so existing domains start at the bottom of the backoff
/// ladder, and `down` removes both without touching the rows.
#[tokio::test]
async fn test_domains_on_demand_failure_streak_defaults_to_zero_and_is_reversible(
) -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261119_000003_add_domain_on_demand_failure_streak";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping domains on-demand streak migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    // An existing database with a failing on-demand domain, one migration short.
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(
        domain_on_demand_streak_columns(&db).await?.is_empty(),
        "columns exist before the migration"
    );
    db.execute_unprepared(
        "INSERT INTO domains (domain, status, is_wildcard, verification_method, last_error, \
         on_demand_backoff_until, created_at, updated_at) \
         VALUES ('app.example.com', 'on_demand_failed', false, 'http-01', 'Connection refused', \
         now() + interval '5 minutes', now(), now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    let columns = domain_on_demand_streak_columns(&db).await?;
    assert_eq!(columns.len(), 2, "both columns exist after up");
    let failure_at = &columns[1];
    assert_eq!(
        failure_at.try_get::<String>("", "column_name")?,
        "on_demand_last_failure_at"
    );
    assert_eq!(failure_at.try_get::<String>("", "is_nullable")?, "YES");
    assert_eq!(
        failure_at.try_get::<String>("", "data_type")?,
        "timestamp with time zone"
    );
    let streak = &columns[0];
    assert_eq!(
        streak.try_get::<String>("", "column_name")?,
        "on_demand_failure_streak"
    );
    assert_eq!(streak.try_get::<String>("", "is_nullable")?, "NO");
    assert_eq!(
        streak.try_get::<Option<String>>("", "column_default")?,
        Some("0".to_string())
    );
    assert_eq!(streak.try_get::<String>("", "data_type")?, "integer");
    let existing = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM domains \
             WHERE on_demand_failure_streak = 0 AND on_demand_last_failure_at IS NULL"
                .to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(existing.try_get::<i32>("", "count")?, 1);

    roll_back_through(&db, MIGRATION).await?;
    assert!(
        domain_on_demand_streak_columns(&db).await?.is_empty(),
        "down leaves the columns in place"
    );
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM domains".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

async fn domain_failure_cause_column(
    db: &DatabaseConnection,
) -> Result<Option<sea_orm::QueryResult>, sea_orm::DbErr> {
    db.query_one(sea_orm::Statement::from_string(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT is_nullable, column_default, data_type \
         FROM information_schema.columns \
         WHERE table_schema = 'public' \
           AND table_name = 'domains' \
           AND column_name = 'failure_cause'"
            .to_string(),
    ))
    .await
}

/// `domains.failure_cause` is added nullable with no default, so existing
/// domains read "no recorded cause" until their next attempt, and `down`
/// removes it without touching the rows.
#[tokio::test]
async fn test_domains_failure_cause_is_nullable_and_reversible() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261119_000004_add_domain_failure_cause";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping domains.failure_cause migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    // An existing database with a failed domain, one migration short.
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(
        domain_failure_cause_column(&db).await?.is_none(),
        "column exists before the migration"
    );
    db.execute_unprepared(
        "INSERT INTO domains (domain, status, is_wildcard, verification_method, last_error, created_at, updated_at) \
         VALUES ('app.example.com', 'failed', false, 'http-01', 'Connection refused', now(), now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    let row = domain_failure_cause_column(&db)
        .await?
        .expect("failure_cause exists after up");
    assert_eq!(row.try_get::<String>("", "is_nullable")?, "YES");
    assert_eq!(row.try_get::<Option<String>>("", "column_default")?, None);
    assert_eq!(row.try_get::<String>("", "data_type")?, "text");
    let existing = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM domains WHERE failure_cause IS NULL".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(existing.try_get::<i32>("", "count")?, 1);

    roll_back_through(&db, MIGRATION).await?;
    assert!(
        domain_failure_cause_column(&db).await?.is_none(),
        "down leaves the column in place"
    );
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM domains".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

/// `(data_type, is_nullable, column_default)` of a `deployments` column, or
/// `None` when it does not exist.
async fn deployments_column(
    db: &DatabaseConnection,
    column: &str,
) -> anyhow::Result<Option<(String, String, Option<String>)>> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT data_type, is_nullable, column_default \
             FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'deployments' \
               AND column_name = $1",
            [column.into()],
        ))
        .await?;
    Ok(match row {
        Some(row) => Some((
            row.try_get("", "data_type")?,
            row.try_get("", "is_nullable")?,
            row.try_get("", "column_default")?,
        )),
        None => None,
    })
}

#[tokio::test]
async fn test_image_user_columns_on_deployments_up_and_down() -> anyhow::Result<()> {
    const TEST: &str = "test_image_user_columns_on_deployments_up_and_down";
    const TARGET: &str = "m20261121_120001_add_image_user_to_deployments";
    if external_db_configured() {
        println!("⏭️  Skipping {TEST}: using external database via TEMPS_TEST_DATABASE_URL");
        return Ok(());
    }

    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("⏭️  Skipping {TEST}: Docker unavailable ({error})");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let before = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == TARGET)
        .unwrap_or_else(|| panic!("migration {TARGET} not found in Migrator"));
    Migrator::up(&db, Some(before as u32)).await?;
    assert_eq!(deployments_column(&db, "runs_as_root").await?, None);
    assert_eq!(deployments_column(&db, "image_user").await?, None);

    Migrator::up(&db, Some(1)).await?;
    // Existing rows were never checked: not root, no recorded user.
    assert_eq!(
        deployments_column(&db, "runs_as_root").await?,
        Some((
            "boolean".to_string(),
            "NO".to_string(),
            Some("false".to_string())
        ))
    );
    assert_eq!(
        deployments_column(&db, "image_user").await?,
        Some(("text".to_string(), "YES".to_string(), None))
    );

    roll_back_through(&db, TARGET).await?;
    assert_eq!(deployments_column(&db, "runs_as_root").await?, None);
    assert_eq!(deployments_column(&db, "image_user").await?, None);

    // Re-applying is safe.
    Migrator::up(&db, None).await?;
    assert!(deployments_column(&db, "runs_as_root").await?.is_some());
    Ok(())
}

/// A downgrade would drop what administrators chose, so it refuses until those
/// rows are removed; the remembered sign-in networks alone do not hold it back.
#[tokio::test]
async fn security_notification_downgrade_keeps_what_administrators_chose() -> anyhow::Result<()> {
    let container = start_pg_container!("security notification downgrade");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261225_000002_security_event_notifications";
    Migrator::up(&db, None).await?;
    db.execute_unprepared(
        "INSERT INTO users(id,name,email) VALUES(9921,'Owner','owner@example.test');
         INSERT INTO user_sign_in_networks(user_id,network_key) VALUES(9921,'network')",
    )
    .await?;
    for (table, insert) in [
        (
            "security_notification_settings",
            "INSERT INTO security_notification_settings(event_key,enabled) VALUES('administrator_granted',false)",
        ),
        (
            "security_notification_destinations",
            "INSERT INTO security_notification_destinations(provider_id) VALUES(NULL)",
        ),
    ] {
        db.execute_unprepared(insert).await?;
        let error = roll_back_through(&db, name)
            .await
            .expect_err("a stored choice must not be discarded");
        assert!(error.to_string().contains("delete those rows"), "{error}");
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT count(*) AS count FROM {table}"),
            ))
            .await?
            .expect("count row");
        assert_eq!(row.try_get::<i64>("", "count")?, 1, "{table}");
        db.execute_unprepared(&format!("DELETE FROM {table}"))
            .await?;
    }
    roll_back_through(&db, name).await?;
    for table in [
        "security_notification_settings",
        "security_notification_destinations",
        "user_sign_in_networks",
    ] {
        assert!(!table_exists(&db, table).await?, "{table}");
    }
    Migrator::up(&db, None).await?;
    assert!(table_exists(&db, "security_notification_settings").await?);
    Ok(())
}

#[tokio::test]
async fn watch_delivery_recovery_migration_preserves_existing_receipts() -> anyhow::Result<()> {
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("watch delivery recovery");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261121_130001_plugin_watch_delivery_recovery";
    let before = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .expect("registered migration");
    Migrator::up(&db, Some(before as u32)).await?;
    db.execute_unprepared(
        r#"
        INSERT INTO external_plugin_actors(id,plugin_name,binary_sha256,source_identity,active)
        VALUES('176aa5c4-24ca-474d-a983-a43031e46794','reports','digest','file',true);
        INSERT INTO plugin_watch_events(actor_id,event_id,source,subject,attributes)
        VALUES('176aa5c4-24ca-474d-a983-a43031e46794','replay','','','{}');
    "#,
    )
    .await?;
    for _ in 0..2 {
        Migrator::up(&db, None).await?;
        assert!(column_exists(&db, "plugin_watch_deliveries", "wake_message_id").await?);
        let row = db.query_one(Statement::from_string(DatabaseBackend::Postgres,
            "SELECT received_at IS NOT NULL AS retained FROM plugin_watch_events WHERE event_id='replay'")).await?.expect("existing receipt");
        assert!(row.try_get::<bool>("", "retained")?);
        roll_back_through(&db, target).await?;
        assert!(!column_exists(&db, "plugin_watch_deliveries", "wake_message_id").await?);
    }
    Migrator::up(&db, None).await?;
    db.execute_unprepared(r#"
        INSERT INTO users(id,name,email) VALUES(9911,'Owner','owner@example.test');
        INSERT INTO sessions(id,user_id,session_token,expires_at,mfa_pending) VALUES(9911,9911,'test-session',now()+interval '1 day',false);
        INSERT INTO ai_conversations(id,public_id,context_type,context_id,created_by) VALUES(9911,'test-chat','assistant','assistant',9911);
        INSERT INTO plugin_chat_watches(conversation_id,actor_id,digest,source,subject,predicate,mode,session_id)
        SELECT 9911,id,'digest','changed','1','{}','wake',9911 FROM external_plugin_actors WHERE plugin_name='reports';
        INSERT INTO ai_messages(id,conversation_id,role,content) VALUES(9911,9911,'user','Resource changed');
        INSERT INTO plugin_watch_deliveries(watch_id,event_id,wake_message_id)
        SELECT id,'prepared',9911 FROM plugin_chat_watches WHERE conversation_id=9911;
    "#).await?;
    let error = roll_back_through(&db, target)
        .await
        .expect_err("prepared wake must survive rollback");
    assert!(error
        .to_string()
        .contains("pending wake has a prepared message"));
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT wake_message_id FROM plugin_watch_deliveries WHERE event_id='prepared'",
        ))
        .await?
        .expect("prepared delivery");
    assert_eq!(row.try_get::<i64>("", "wake_message_id")?, 9911);
    db.execute_unprepared(
        "UPDATE plugin_watch_deliveries SET status='skipped' WHERE event_id='prepared'",
    )
    .await?;
    roll_back_through(&db, target).await?;
    Ok(())
}

/// `(data_type, is_nullable)` of `visitor_activity_reports.cooldown_until`, or
/// `None` when it does not exist.
async fn visitor_activity_cooldown_column(
    db: &DatabaseConnection,
) -> anyhow::Result<Option<(String, String)>> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT data_type, is_nullable FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'visitor_activity_reports' \
               AND column_name = 'cooldown_until'"
                .to_string(),
        ))
        .await?;
    Ok(match row {
        Some(row) => Some((
            row.try_get("", "data_type")?,
            row.try_get("", "is_nullable")?,
        )),
        None => None,
    })
}

/// Existing activity reports get no cooldown (NULL), so an upgrade never blocks
/// a report run; `down` removes the column and keeps the rows.
#[tokio::test]
async fn test_visitor_activity_cooldown_is_nullable_and_reversible() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261122_000001_visitor_activity_cooldown";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!(
                    "Skipping visitor_activity_reports.cooldown_until migration test: Docker unavailable"
                );
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(visitor_activity_cooldown_column(&db).await?.is_none());
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (1, 'Sample site', 'sample-site', 'sample', 'example', '/', 'main', 'static', now(), now()); \
         INSERT INTO visitor_activity_reports (project_id, settings, daily_enabled, last_started_at) \
         VALUES (1, '{}'::jsonb, false, now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert_eq!(
        visitor_activity_cooldown_column(&db).await?,
        Some(("timestamp with time zone".to_string(), "YES".to_string()))
    );
    let unblocked = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM visitor_activity_reports WHERE cooldown_until IS NULL"
                .to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(unblocked.try_get::<i32>("", "count")?, 1);

    roll_back_through(&db, MIGRATION).await?;
    assert!(visitor_activity_cooldown_column(&db).await?.is_none());
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM visitor_activity_reports".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

/// The runtime model catalog tables (ADR 113) are new, so an upgrade changes
/// no existing row. A settings row takes the documented defaults, only one
/// settings row can exist, the interval is bounded and a model is stored
/// once per provider. `down` drops the three tables.
#[tokio::test]
async fn test_ai_model_catalog_tables_default_bound_and_reverse() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261123_000001_ai_model_catalog";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping AI model catalog migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    for table in [
        "ai_model_catalog_settings",
        "ai_model_catalog_entries",
        "ai_agent_cli_settings",
    ] {
        assert!(
            !table_exists(&db, table).await?,
            "{table} before the migration"
        );
    }

    Migrator::up(&db, None).await?;
    db.execute_unprepared("INSERT INTO ai_model_catalog_settings (id) VALUES (1)")
        .await?;
    db.execute_unprepared("INSERT INTO ai_agent_cli_settings (id) VALUES (1)")
        .await?;
    let defaults = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT s.source_url IS NULL AS default_source, s.auto_refresh, \
                    s.refresh_interval_hours, s.discover_provider_models, s.entry_count, \
                    a.auto_update \
             FROM ai_model_catalog_settings s, ai_agent_cli_settings a"
                .to_string(),
        ))
        .await?
        .expect("defaults row");
    assert!(defaults.try_get::<bool>("", "default_source")?);
    assert!(defaults.try_get::<bool>("", "auto_refresh")?);
    assert_eq!(defaults.try_get::<i32>("", "refresh_interval_hours")?, 24);
    assert!(defaults.try_get::<bool>("", "discover_provider_models")?);
    assert_eq!(defaults.try_get::<i32>("", "entry_count")?, 0);
    assert!(!defaults.try_get::<bool>("", "auto_update")?);

    for rejected in [
        "INSERT INTO ai_model_catalog_settings (id) VALUES (2)",
        "INSERT INTO ai_agent_cli_settings (id) VALUES (2)",
        "UPDATE ai_model_catalog_settings SET refresh_interval_hours = 0",
        "UPDATE ai_model_catalog_settings SET refresh_interval_hours = 169",
    ] {
        assert!(
            db.execute_unprepared(rejected).await.is_err(),
            "{rejected} must be rejected"
        );
    }

    let entry = "INSERT INTO ai_model_catalog_entries \
                 (provider, model_id, display_name, input_per_million, output_per_million, \
                  source_url, fetched_at) \
                 VALUES ('openai', 'example-model', 'Example', 1.0, 2.0, \
                         'https://catalog.example.com/api.json', now())";
    db.execute_unprepared(entry).await?;
    assert!(
        db.execute_unprepared(entry).await.is_err(),
        "a model is stored once per provider"
    );
    db.execute_unprepared(
        "INSERT INTO ai_model_catalog_entries \
         (provider, model_id, display_name, source_url, fetched_at) \
         VALUES ('openrouter', 'example-model', 'Example', 'https://catalog.example.com/api.json', now())",
    )
    .await?;

    roll_back_through(&db, MIGRATION).await?;
    for table in [
        "ai_model_catalog_settings",
        "ai_model_catalog_entries",
        "ai_agent_cli_settings",
    ] {
        assert!(!table_exists(&db, table).await?, "{table} after down");
    }
    Ok(())
}

/// `visitor.environment_id` stored "no environment" as a `0` sentinel (#2029).
/// `up` makes the column nullable and turns existing `0` rows into `NULL`,
/// leaving real environment ids alone; `down` maps `NULL` back to `0` and
/// restores `NOT NULL`, losing nothing because the two meant the same thing.
#[tokio::test]
async fn test_visitor_environment_zero_becomes_null_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261124_000002_nullable_visitor_environment";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping visitor.environment_id migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(
        visitor_environment_nullable(&db).await?,
        "NO",
        "before the migration"
    );
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (1, 'Sample site', 'sample-site', 'sample', 'example', '/', 'main', 'static', now(), now()); \
         INSERT INTO visitor (visitor_id, first_seen, last_seen, project_id, environment_id) VALUES \
           ('visitor-no-environment', now(), now(), 1, 0), \
           ('visitor-with-environment', now(), now(), 1, 4)",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert_eq!(visitor_environment_nullable(&db).await?, "YES");
    assert_eq!(
        visitor_environments(&db).await?,
        vec![
            ("visitor-no-environment".to_string(), None),
            ("visitor-with-environment".to_string(), Some(4)),
        ]
    );
    db.execute_unprepared(
        "INSERT INTO visitor (visitor_id, first_seen, last_seen, project_id, environment_id) \
         VALUES ('visitor-written-after-upgrade', now(), now(), 1, NULL)",
    )
    .await?;

    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(visitor_environment_nullable(&db).await?, "NO");
    assert_eq!(
        visitor_environments(&db).await?,
        vec![
            ("visitor-no-environment".to_string(), Some(0)),
            ("visitor-with-environment".to_string(), Some(4)),
            ("visitor-written-after-upgrade".to_string(), Some(0)),
        ]
    );
    Ok(())
}

async fn visitor_environment_nullable(db: &DatabaseConnection) -> anyhow::Result<String> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_name = 'visitor' AND column_name = 'environment_id'"
                .to_string(),
        ))
        .await?
        .expect("visitor.environment_id column");
    Ok(row.try_get("", "is_nullable")?)
}

async fn visitor_environments(
    db: &DatabaseConnection,
) -> anyhow::Result<Vec<(String, Option<i32>)>> {
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT visitor_id, environment_id FROM visitor ORDER BY visitor_id".to_string(),
        ))
        .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("", "visitor_id")?,
                row.try_get("", "environment_id")?,
            ))
        })
        .collect()
}

async fn sandbox_egress_recording_column(
    db: &DatabaseConnection,
) -> anyhow::Result<Option<(String, String, Option<String>)>> {
    egress_recording_column(db, "sandboxes").await
}

/// The type, nullability and default of `<table>.egress_recording`, the
/// opt-in every recordable workload kind keeps on its own row.
async fn egress_recording_column(
    db: &DatabaseConnection,
    table: &str,
) -> anyhow::Result<Option<(String, String, Option<String>)>> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT data_type, is_nullable, column_default FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = $1 \
               AND column_name = 'egress_recording'",
            [table.into()],
        ))
        .await?;
    Ok(match row {
        Some(row) => Some((
            row.try_get("", "data_type")?,
            row.try_get("", "is_nullable")?,
            row.try_get("", "column_default")?,
        )),
        None => None,
    })
}

/// Recording outbound connections is opt-in: an existing sandbox, and a new
/// one that does not ask, has it off. `down` removes the column and keeps
/// the sandboxes.
#[tokio::test]
async fn test_sandbox_egress_recording_defaults_off_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000003_sandbox_egress_recording";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping sandboxes.egress_recording migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(sandbox_egress_recording_column(&db).await?.is_none());
    db.execute_unprepared(
        "INSERT INTO users (id, name, email) VALUES (7101, 'Test user', 'user@example.com'); \
         INSERT INTO sandboxes (id, public_id, name, user_id, status, backend) \
         VALUES (7101, 'sbx_existing', 'existing', 7101, 'running', 'docker')",
    )
    .await?;

    Migrator::up(&db, None).await?;
    let (data_type, nullable, default) = sandbox_egress_recording_column(&db)
        .await?
        .expect("the column exists after up");
    assert_eq!(data_type, "boolean");
    assert_eq!(nullable, "NO");
    assert_eq!(default.as_deref(), Some("false"));
    let off = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM sandboxes WHERE egress_recording = false"
                .to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(
        off.try_get::<i32>("", "count")?,
        1,
        "existing sandboxes stay off"
    );

    roll_back_through(&db, MIGRATION).await?;
    assert!(sandbox_egress_recording_column(&db).await?.is_none());
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM sandboxes".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

/// Recording an environment's outbound connections is opt-in: an existing
/// environment has it off. `down` removes the column and keeps the
/// environment.
#[tokio::test]
async fn test_environment_egress_recording_defaults_off_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000007_environment_egress_recording";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!(
                    "Skipping environments.egress_recording migration test: Docker unavailable"
                );
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(egress_recording_column(&db, "environments")
        .await?
        .is_none());
    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('recorded', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'recorded'); \
         INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, \
         updated_at, project_id) \
         SELECT 'production', 'production', 'recorded-production', 'recorded.test', '[]', \
         now(), now(), id FROM projects WHERE slug = 'recorded'",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert_eq!(
        egress_recording_column(&db, "environments").await?,
        Some((
            "boolean".to_string(),
            "NO".to_string(),
            Some("false".to_string())
        ))
    );
    let off = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM environments WHERE egress_recording = false"
                .to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(
        off.try_get::<i32>("", "count")?,
        1,
        "existing environments stay off"
    );

    roll_back_through(&db, MIGRATION).await?;
    assert!(egress_recording_column(&db, "environments")
        .await?
        .is_none());
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM environments".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

async fn network_policy_revision_triggers(db: &DatabaseConnection) -> anyhow::Result<Vec<String>> {
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT tgname FROM pg_trigger WHERE NOT tgisinternal \
               AND tgname IN ('sandboxes_network_policy_revision_update', \
                 'service_members_network_policy_revision', \
                 'service_endpoints_network_policy_revision', \
                 'nodes_network_policy_revision', \
                 'network_config_network_policy_revision') ORDER BY tgname"
                .to_string(),
        ))
        .await?;
    rows.iter()
        .map(|row| row.try_get::<String>("", "tgname").map_err(Into::into))
        .collect()
}

async fn network_policy_revision(db: &DatabaseConnection) -> anyhow::Result<i64> {
    Ok(db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT revision FROM network_policy_state WHERE id = 0".to_string(),
        ))
        .await?
        .expect("state row")
        .try_get("", "revision")?)
}

/// Every table a node's policy snapshot reads bumps the revision once the
/// migration is in, and only on the columns a snapshot reads; `down`
/// removes the triggers and leaves the revision row alone.
#[tokio::test]
async fn test_network_policy_revision_inputs_bump_and_reverse() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000004_network_policy_revision_inputs";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping network policy revision migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    assert_eq!(network_policy_revision_triggers(&db).await?.len(), 5);
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address) \
         VALUES ('worker-1', 'x', 'https://10.201.0.9:3100', '10.201.0.9')",
    )
    .await?;
    let before = network_policy_revision(&db).await?;
    db.execute_unprepared("UPDATE nodes SET last_heartbeat = now()")
        .await?;
    assert_eq!(network_policy_revision(&db).await?, before, "a heartbeat");
    db.execute_unprepared("UPDATE nodes SET private_address = '10.201.0.10'")
        .await?;
    assert!(network_policy_revision(&db).await? > before, "an address");

    roll_back_through(&db, MIGRATION).await?;
    assert!(network_policy_revision_triggers(&db).await?.is_empty());
    let after_down = network_policy_revision(&db).await?;
    db.execute_unprepared("UPDATE nodes SET private_address = '10.201.0.11'")
        .await?;
    assert_eq!(network_policy_revision(&db).await?, after_down);
    Ok(())
}

/// `off` is accepted next to `legacy` after the migration and rows are not
/// rewritten; `down` turns `off` back into `legacy` and refuses `off` again.
#[tokio::test]
async fn test_network_policy_mode_off_is_accepted_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000005_network_policy_mode_off";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping network policy mode migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address) \
         VALUES ('worker-1', 'x', 'https://10.201.0.9:3100', '10.201.0.9')",
    )
    .await?;
    assert!(db
        .execute_unprepared("UPDATE nodes SET network_policy_mode = 'off'")
        .await
        .is_err());

    Migrator::up(&db, None).await?;
    let stored = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT network_policy_mode FROM nodes".to_string(),
        ))
        .await?
        .expect("row");
    assert_eq!(
        stored.try_get::<String>("", "network_policy_mode")?,
        "legacy"
    );
    db.execute_unprepared(
        "UPDATE nodes SET network_policy_mode = 'off'; \
         UPDATE control_plane_node_settings SET network_policy_mode = 'off'",
    )
    .await?;
    assert!(db
        .execute_unprepared("UPDATE nodes SET network_policy_mode = 'paused'")
        .await
        .is_err());

    roll_back_through(&db, MIGRATION).await?;
    for table in ["nodes", "control_plane_node_settings"] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT network_policy_mode FROM {table}"),
            ))
            .await?
            .expect("row");
        assert_eq!(
            row.try_get::<String>("", "network_policy_mode")?,
            "legacy",
            "{table}"
        );
    }
    assert!(db
        .execute_unprepared("UPDATE control_plane_node_settings SET network_policy_mode = 'off'")
        .await
        .is_err());
    Ok(())
}

/// A log record can be owned by a workload (kind and id) with or without a
/// project: older rows keep working, compressed
/// chunks are not rewritten and accept records without a project, and
/// `down` removes the columns and the records that had no project.
#[tokio::test]
async fn test_otel_log_events_workload_owner_is_added_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000006_otel_log_events_workload_owner";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping otel log workload owner migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    // A workload log row written before the column exists.
    db.execute_unprepared(
        "INSERT INTO otel_log_events (project_id, service_name, timestamp, \
         observed_timestamp, severity, body) \
         VALUES (1, 'api', NOW(), NOW(), 'INFO', 'before')",
    )
    .await?;
    // A compressed chunk from before, as every install older than the
    // compression policy has: adding the column and the index must not
    // need it decompressed.
    db.execute_unprepared(
        "INSERT INTO otel_log_events (project_id, service_name, timestamp, \
         observed_timestamp, severity, body) \
         VALUES (1, 'api', NOW() - INTERVAL '10 days', NOW(), 'INFO', 'compressed'); \
         SELECT compress_chunk(c) FROM show_chunks('otel_log_events', \
         older_than => NOW() - INTERVAL '5 days') c;",
    )
    .await?;
    let compressed = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM timescaledb_information.chunks \
             WHERE hypertable_name = 'otel_log_events' AND is_compressed"
                .to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(
        compressed.try_get::<i64>("", "n")?,
        1,
        "one compressed chunk"
    );

    Migrator::up(&db, None).await?;
    // One record of a sandbox in a project, one of a sandbox without a
    // project, and one written into the compressed chunk without a project.
    db.execute_unprepared(
        "INSERT INTO otel_log_events (project_id, service_name, timestamp, \
         observed_timestamp, severity, body, workload_kind, workload_id) VALUES \
         (1, 'temps-egress-proxy', NOW(), NOW(), 'INFO', 'recorded', 'sandbox', 42), \
         (NULL, 'temps-egress-proxy', NOW(), NOW(), 'INFO', 'unowned', 'sandbox', 43), \
         (NULL, 'temps-egress-proxy', NOW() - INTERVAL '10 days', NOW(), 'INFO', \
          'unowned compressed', 'deployment', 7)",
    )
    .await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT body, project_id, workload_kind, workload_id FROM otel_log_events \
             ORDER BY body"
                .to_string(),
        ))
        .await?;
    type Row = (String, Option<i32>, Option<String>, Option<i64>);
    let rows: Vec<Row> = rows
        .iter()
        .map(|row| {
            Ok((
                row.try_get("", "body")?,
                row.try_get("", "project_id")?,
                row.try_get("", "workload_kind")?,
                row.try_get("", "workload_id")?,
            ))
        })
        .collect::<Result<_, sea_orm::DbErr>>()?;
    let owned = |body: &str, project: Option<i32>, workload: Option<(&str, i64)>| {
        (
            body.to_string(),
            project,
            workload.map(|(kind, _)| kind.to_string()),
            workload.map(|(_, id)| id),
        )
    };
    assert_eq!(
        rows,
        vec![
            owned("before", Some(1), None),
            owned("compressed", Some(1), None),
            owned("recorded", Some(1), Some(("sandbox", 42))),
            owned("unowned", None, Some(("sandbox", 43))),
            owned("unowned compressed", None, Some(("deployment", 7))),
        ]
    );
    // The migration adds no index: building one on the log table would
    // block ingestion, so `temps_schema` builds it after boot.
    let index = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 AS present FROM pg_indexes \
             WHERE indexname = 'idx_otel_logs_workload_timestamp'"
                .to_string(),
        ))
        .await?;
    assert!(index.is_none(), "the index is built after boot, not here");

    // Down never deletes telemetry on its own: while records without a
    // project exist it refuses, saying how to proceed, and the schema and
    // every record stay.
    let refused = roll_back_through(&db, MIGRATION)
        .await
        .expect_err("down refuses while records without a project exist");
    assert!(
        refused.to_string().contains("without a project"),
        "{refused}"
    );
    async fn count(db: &sea_orm::DatabaseConnection, sql: String) -> Result<i64, sea_orm::DbErr> {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                sql,
            ))
            .await?
            .expect("a count");
        row.try_get::<i64>("", "n")
    }
    let remaining = count(
        &db,
        format!("SELECT count(*) AS n FROM seaql_migrations WHERE version >= '{MIGRATION}'"),
    )
    .await?;
    assert!(remaining >= 1, "the migration is still applied");
    let all = || "SELECT count(*) AS n FROM otel_log_events".to_string();
    assert_eq!(count(&db, all()).await?, 5, "no record is deleted");

    // The operator removes them, as the error says; then down goes through.
    db.execute_unprepared("DELETE FROM otel_log_events WHERE project_id IS NULL")
        .await?;
    Migrator::down(&db, Some(remaining as u32)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name, is_nullable FROM information_schema.columns \
             WHERE table_name = 'otel_log_events' \
               AND column_name IN ('workload_kind', 'workload_id', 'project_id')"
                .to_string(),
        ))
        .await?;
    let columns: Vec<(String, String)> = columns
        .iter()
        .map(|row| {
            Ok((
                row.try_get("", "column_name")?,
                row.try_get("", "is_nullable")?,
            ))
        })
        .collect::<Result<_, sea_orm::DbErr>>()?;
    assert_eq!(
        columns,
        vec![("project_id".to_string(), "NO".to_string())],
        "down drops the workload columns and requires a project again"
    );
    assert_eq!(
        count(&db, all()).await?,
        3,
        "the records with a project are kept"
    );
    Ok(())
}

/// `status_monitor_interval_changes` records the interval a monitor had
/// before each change, so uptime coverage of windows that have ended does not
/// move with a later interval change (#2039). Rows need a monitor, reject a
/// non-positive interval and go with their monitor; `down` drops the table.
#[tokio::test]
async fn test_status_monitor_interval_changes_table_up_and_down() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000001_status_monitor_interval_changes";
    const TABLE: &str = "status_monitor_interval_changes";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping monitor interval history migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(
        !table_exists(&db, TABLE).await?,
        "{TABLE} before the migration"
    );
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (1, 'Sample site', 'sample-site', 'sample', 'example', '/', 'main', 'static', now(), now()); \
         INSERT INTO status_monitors (id, project_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         VALUES (7, 1, 'Sample monitor', 'web', 60, true, now(), now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert!(table_exists(&db, TABLE).await?, "{TABLE} after up");
    db.execute_unprepared(
        "INSERT INTO status_monitor_interval_changes (monitor_id, previous_interval_seconds) \
         VALUES (7, 60)",
    )
    .await?;
    for rejected in [
        "INSERT INTO status_monitor_interval_changes (monitor_id, previous_interval_seconds) VALUES (7, 0)",
        "INSERT INTO status_monitor_interval_changes (monitor_id, previous_interval_seconds) VALUES (999, 60)",
    ] {
        assert!(
            db.execute_unprepared(rejected).await.is_err(),
            "{rejected} must be rejected"
        );
    }
    db.execute_unprepared("DELETE FROM status_monitors WHERE id = 7")
        .await?;
    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM status_monitor_interval_changes".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(
        remaining.try_get::<i64>("", "n")?,
        0,
        "rows go with their monitor"
    );

    roll_back_through(&db, MIGRATION).await?;
    assert!(!table_exists(&db, TABLE).await?, "{TABLE} after down");
    Ok(())
}

/// Whether each catalog capability was stated lives in new `*_stated`
/// columns, leaving `supports_*` `NOT NULL` so the previous binary still reads
/// every row: existing rows and rows inserted without the new columns count as
/// stated, and `down` drops the three columns.
#[tokio::test]
async fn test_ai_model_catalog_capabilities_become_unknown_and_reverse() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261125_000002_ai_model_catalog_unknown_capabilities";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!(
                    "Skipping AI model catalog capability migration test: Docker unavailable"
                );
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    db.execute_unprepared(
        "INSERT INTO ai_model_catalog_entries \
         (provider, model_id, display_name, supports_tools, source_url, fetched_at) \
         VALUES ('openai', 'existing-model', 'Existing', TRUE, 'https://catalog.example.com/api.json', now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    // The previous binary inserts without the new columns.
    db.execute_unprepared(
        "INSERT INTO ai_model_catalog_entries \
         (provider, model_id, display_name, source_url, fetched_at) \
         VALUES ('openai', 'previous-binary-model', 'Previous', 'https://catalog.example.com/api.json', now())",
    )
    .await?;
    // The new binary records an unknown capability as FALSE, not stated.
    db.execute_unprepared(
        "INSERT INTO ai_model_catalog_entries \
         (provider, model_id, display_name, supports_vision, vision_stated, source_url, fetched_at) \
         VALUES ('openai', 'silent-model', 'Silent', FALSE, FALSE, 'https://catalog.example.com/api.json', now())",
    )
    .await?;
    let stated = |model: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT tools_stated, vision_stated, reasoning_stated \
                 FROM ai_model_catalog_entries WHERE model_id = $1",
                [model.into()],
            ))
            .await
            .map(|row| {
                let row = row.expect("entry");
                (
                    row.try_get::<bool>("", "tools_stated").expect("tools"),
                    row.try_get::<bool>("", "vision_stated").expect("vision"),
                    row.try_get::<bool>("", "reasoning_stated")
                        .expect("reasoning"),
                )
            })
        }
    };
    assert_eq!(stated("existing-model").await?, (true, true, true));
    assert_eq!(stated("previous-binary-model").await?, (true, true, true));
    assert_eq!(stated("silent-model").await?, (true, false, true));
    assert!(
        db.execute_unprepared(
            "UPDATE ai_model_catalog_entries SET supports_tools = NULL WHERE model_id = 'silent-model'"
        )
        .await
        .is_err(),
        "supports_tools stays NOT NULL for the previous binary"
    );

    roll_back_through(&db, MIGRATION).await?;
    for column in ["tools_stated", "vision_stated", "reasoning_stated"] {
        assert!(
            !column_exists(&db, "ai_model_catalog_entries", column).await?,
            "{column} after down"
        );
    }
    Ok(())
}

/// A monitor's accepted statuses default to NULL, the new default, for
/// existing rows and for the previous binary's inserts; a monitor of a target
/// outside Temps may not carry one; recorded checks keep no status code they
/// never had. Both columns go on an already compressed `status_checks` chunk,
/// and `down` drops them.
#[tokio::test]
async fn test_status_monitor_accepted_statuses_default_and_reverse() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261203_000001_status_monitor_accepted_statuses";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping monitor accepted statuses migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    for (table, column) in [
        ("status_monitors", "accepted_statuses"),
        ("status_checks", "http_status"),
    ] {
        assert!(
            !column_exists(&db, table, column).await?,
            "{table}.{column}"
        );
    }
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (1, 'Sample site', 'sample-site', 'sample', 'example', '/', 'main', 'static', now(), now()); \
         INSERT INTO status_monitors (id, project_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         VALUES (7, 1, 'Sample monitor', 'web', 60, true, now(), now()); \
         INSERT INTO status_monitors (id, project_id, name, monitor_type, check_interval_seconds, is_active, check_kind, target, check_spec, created_at, updated_at) \
         VALUES (8, 1, 'Sample target', 'http', 60, true, 'http', 'https://status.example.com/', '{}', now(), now()); \
         INSERT INTO status_checks (monitor_id, status, checked_at, error_message, created_at) \
         VALUES (7, 'degraded', now() - interval '40 days', 'HTTP 404 Not Found (after 1 attempts)', now() - interval '40 days'); \
         SELECT compress_chunk(c, true) FROM show_chunks('status_checks', older_than => interval '35 days') c;",
    )
    .await?;

    Migrator::up(&db, None).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT m.accepted_statuses IS NULL AS by_default, c.http_status, c.status \
             FROM status_monitors m JOIN status_checks c ON c.monitor_id = m.id WHERE m.id = 7",
        ))
        .await?
        .expect("the monitor and its check");
    assert!(row.try_get::<bool>("", "by_default")?);
    assert_eq!(row.try_get::<Option<i16>>("", "http_status")?, None);
    assert_eq!(
        row.try_get::<String>("", "status")?,
        "degraded",
        "history is not rewritten"
    );
    db.execute_unprepared(
        "UPDATE status_monitors SET accepted_statuses = '[\"2xx\", \"401\"]' WHERE id = 7; \
         INSERT INTO status_checks (monitor_id, status, checked_at, http_status, created_at) \
         VALUES (7, 'operational', now(), 401, now()); \
         INSERT INTO status_monitors (id, project_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         VALUES (9, 1, 'From the previous binary', 'web', 60, true, now(), now())",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "UPDATE status_monitors SET accepted_statuses = '[\"200\"]' WHERE id = 8"
        )
        .await
        .is_err(),
        "a target monitor has check_spec.expected_status"
    );

    roll_back_through(&db, MIGRATION).await?;
    for (table, column) in [
        ("status_monitors", "accepted_statuses"),
        ("status_checks", "http_status"),
    ] {
        assert!(
            !column_exists(&db, table, column).await?,
            "{table}.{column} after down"
        );
    }
    // And up again, with the rows that exist by now.
    Migrator::up(&db, None).await?;
    Ok(())
}

/// A monitor's failure threshold is NULL for existing and old-binary rows, only 2 to 10 is stored, and `down` drops it.
#[tokio::test]
async fn test_status_monitor_failure_threshold_default_and_reverse() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261223_000003_status_monitor_failure_threshold";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping monitor failure threshold migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(!column_exists(&db, "status_monitors", "failure_threshold").await?);
    assert!(!column_exists(&db, "status_checks", "checked_subject").await?);
    // A constraint of the same name on another table does not stand in for
    // the range check on this one.
    db.execute_unprepared(
        "ALTER TABLE projects ADD CONSTRAINT status_monitors_failure_threshold_range CHECK (true)",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (1, 'Sample site', 'sample-site', 'sample', 'example', '/', 'main', 'static', now(), now()); \
         INSERT INTO status_monitors (id, project_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         VALUES (7, 1, 'Sample monitor', 'web', 60, true, now(), now());",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert!(column_exists(&db, "status_checks", "checked_subject").await?);
    let threshold = |id: i32| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT failure_threshold FROM status_monitors WHERE id = {id}"),
            ))
            .await?
            .expect("the monitor")
            .try_get::<Option<i32>>("", "failure_threshold")
            .map_err(anyhow::Error::from)
        }
    };
    assert_eq!(
        threshold(7).await?,
        None,
        "an existing monitor keeps the default"
    );
    db.execute_unprepared(
        "UPDATE status_monitors SET failure_threshold = 3 WHERE id = 7; \
         INSERT INTO status_monitors (id, project_id, name, monitor_type, check_interval_seconds, is_active, created_at, updated_at) \
         VALUES (9, 1, 'From the previous binary', 'web', 60, true, now(), now())",
    )
    .await?;
    assert_eq!(threshold(7).await?, Some(3));
    assert_eq!(threshold(9).await?, None);
    for refused in [0, 1, 11] {
        assert!(
            db.execute_unprepared(&format!(
                "UPDATE status_monitors SET failure_threshold = {refused} WHERE id = 9"
            ))
            .await
            .is_err(),
            "{refused} is not a stored threshold"
        );
    }

    roll_back_through(&db, MIGRATION).await?;
    assert!(
        !column_exists(&db, "status_monitors", "failure_threshold").await?,
        "dropped by down"
    );
    assert!(
        !column_exists(&db, "status_checks", "checked_subject").await?,
        "dropped by down"
    );
    // And up again, with the rows that exist by now.
    Migrator::up(&db, None).await?;
    assert_eq!(threshold(7).await?, None, "down dropped the stored value");
    Ok(())
}

/// The type and nullability of `external_services.<column>`.
async fn external_services_column(
    db: &DatabaseConnection,
    column: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT data_type, is_nullable FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'external_services' \
               AND column_name = $1",
            [column.into()],
        ))
        .await?;
    Ok(match row {
        Some(row) => Some((
            row.try_get("", "data_type")?,
            row.try_get("", "is_nullable")?,
        )),
        None => None,
    })
}

/// A cluster claim gets its own token and heartbeat. Both are nullable, so
/// a claim left by an older binary (status only) reads as having neither
/// and is aged by `updated_at` as before. `down` drops both and keeps the
/// service.
#[tokio::test]
async fn test_external_services_claim_token_is_nullable_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261205_000002_add_external_services_claim_token";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!(
                    "Skipping external_services claim token migration test: Docker unavailable"
                );
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(external_services_column(&db, "claim_token")
        .await?
        .is_none());
    assert!(external_services_column(&db, "claim_heartbeat_at")
        .await?
        .is_none());
    // A cluster an older binary left holding a member restart claim.
    db.execute_unprepared(
        "INSERT INTO external_services \
         (id, name, service_type, status, topology, created_at, updated_at) \
         VALUES (7201, 'ha-existing', 'postgres', 'restarting', 'cluster', now(), now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert_eq!(
        external_services_column(&db, "claim_token").await?,
        Some(("uuid".to_string(), "YES".to_string()))
    );
    assert_eq!(
        external_services_column(&db, "claim_heartbeat_at").await?,
        Some(("timestamp with time zone".to_string(), "YES".to_string()))
    );
    let existing = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM external_services \
             WHERE id = 7201 AND status = 'restarting' \
               AND claim_token IS NULL AND claim_heartbeat_at IS NULL"
                .to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(
        existing.try_get::<i32>("", "count")?,
        1,
        "an existing claim has no token or heartbeat"
    );
    db.execute_unprepared(
        "UPDATE external_services SET claim_token = gen_random_uuid(), \
         claim_heartbeat_at = now() WHERE id = 7201",
    )
    .await?;

    roll_back_through(&db, MIGRATION).await?;
    assert!(external_services_column(&db, "claim_token")
        .await?
        .is_none());
    assert!(external_services_column(&db, "claim_heartbeat_at")
        .await?
        .is_none());
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*)::int AS count FROM external_services WHERE id = 7201".to_string(),
        ))
        .await?
        .expect("count row");
    assert_eq!(kept.try_get::<i32>("", "count")?, 1);
    Ok(())
}

#[tokio::test]
async fn test_error_group_short_ids_backfill_in_first_seen_order_and_keep_counting(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping error group short id migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping error group short id migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000001_error_group_short_ids";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;

    let project = |slug: &str| {
        format!(
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('{slug}', '', '', '.', 'main', 'dockerfile', now(), now(), '{slug}') RETURNING id"
        )
    };
    let mut project_ids = Vec::new();
    for slug in ["shop", "blog"] {
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                project(slug),
            ))
            .await?
            .expect("inserted project");
        project_ids.push(row.try_get::<i32>("", "id")?);
    }
    let (shop, blog) = (project_ids[0], project_ids[1]);
    let group = |project_id: i32, title: &str, days_ago: i32| {
        format!(
            "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, \
             status, project_id, created_at, updated_at) \
             VALUES ('{title}', 'TypeError', now() - interval '{days_ago} days', now(), 1, \
                     'unresolved', {project_id}, now(), now())"
        )
    };
    // Inserted out of first-seen order: numbering follows first_seen.
    db.execute_unprepared(&group(shop, "newest", 1)).await?;
    db.execute_unprepared(&group(shop, "oldest", 9)).await?;
    db.execute_unprepared(&group(shop, "middle", 5)).await?;
    db.execute_unprepared(&group(blog, "only", 3)).await?;

    Migrator::up(&db, Some(1)).await?;
    // The migration adds the columns and the trigger only: existing groups
    // are numbered afterwards, in committed batches.
    let unnumbered: i64 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM error_groups WHERE short_id_number IS NULL".to_string(),
        ))
        .await?
        .expect("count")
        .try_get("", "n")?;
    assert_eq!(unnumbered, 4, "the migration rewrites no existing group");
    // A group created before the backfill runs takes the counter's number;
    // the backfill continues after it instead of reusing it.
    db.execute_unprepared(&group(blog, "between", 0)).await?;

    // Batches read unnumbered groups through a partial index in the order
    // they number them, instead of scanning and sorting every remaining
    // group of the project per batch.
    temps_migrations::index_unnumbered_error_groups(&db).await;
    let txn = db.begin().await?;
    txn.execute_unprepared("SET LOCAL enable_seqscan = off")
        .await?;
    let plan = txn
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "EXPLAIN SELECT id, first_seen FROM error_groups \
                 WHERE project_id = {shop} AND short_id_number IS NULL \
                 ORDER BY first_seen, id LIMIT 2000"
            ),
        ))
        .await?
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    txn.rollback().await?;
    assert!(
        plan.contains(temps_migrations::UNNUMBERED_GROUPS_INDEX) && !plan.contains("Sort"),
        "a batch reads its groups in order through the index:\n{plan}"
    );

    // Another server mid-batch holds the upgrade's lock: this one leaves the
    // work to it instead of waiting or failing.
    let holder = db.begin().await?;
    holder
        .execute_unprepared(
            "SELECT pg_advisory_xact_lock(hashtext('temps:error-group-short-id-backfill'))",
        )
        .await?;
    assert_eq!(
        temps_migrations::short_id_batch(&db).await?,
        temps_migrations::Batch::Busy
    );
    holder.rollback().await?;

    temps_migrations::backfill_error_group_short_ids(&db).await?;
    // A server that saw the marker before this one dropped it finds the
    // work done instead of failing on the missing table.
    assert_eq!(
        temps_migrations::short_id_batch(&db).await?,
        temps_migrations::Batch::Finished
    );
    let index_left: bool = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT to_regclass('{}') IS NOT NULL AS present",
                temps_migrations::UNNUMBERED_GROUPS_INDEX
            ),
        ))
        .await?
        .expect("index lookup")
        .try_get("", "present")?;
    assert!(!index_left, "a finished backfill drops its index");
    let marker_left: bool = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('error_group_short_id_backfill') IS NOT NULL AS present"
                .to_string(),
        ))
        .await?
        .expect("marker")
        .try_get("", "present")?;
    assert!(!marker_left, "a finished backfill removes its marker");
    let numbers = || {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT p.slug, g.title, g.short_id_number FROM error_groups g \
             JOIN projects p ON p.id = g.project_id ORDER BY p.slug, g.short_id_number"
                .to_string(),
        ))
    };
    let read = |rows: Vec<sea_orm::QueryResult>| {
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<String>("", "slug")?,
                    row.try_get::<String>("", "title")?,
                    row.try_get::<i32>("", "short_id_number")?,
                ))
            })
            .collect::<Result<Vec<_>, sea_orm::DbErr>>()
    };
    let expected = |rows: &[(&str, &str, i32)]| {
        rows.iter()
            .map(|(s, t, n)| (s.to_string(), t.to_string(), *n))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        read(numbers().await?)?,
        expected(&[
            ("blog", "between", 1),
            ("blog", "only", 2),
            ("shop", "oldest", 1),
            ("shop", "middle", 2),
            ("shop", "newest", 3),
        ])
    );

    // New groups continue after the backfilled numbers, per project.
    db.execute_unprepared(&group(shop, "after upgrade", 0))
        .await?;
    db.execute_unprepared(&group(blog, "after upgrade", 0))
        .await?;
    let after = read(numbers().await?)?;
    assert!(after.contains(&("shop".to_string(), "after upgrade".to_string(), 4)));
    assert!(after.contains(&("blog".to_string(), "after upgrade".to_string(), 3)));

    // Only the target was applied above, so one step reverts exactly it.
    Migrator::down(&db, Some(1)).await?;
    let column = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'error_groups' AND column_name IN ('short_id_number', 'resolved_in_release')"
                .to_string(),
        ))
        .await?;
    assert!(column.is_empty(), "both columns are gone after down");
    db.execute_unprepared(&group(shop, "after downgrade", 0))
        .await?;

    Migrator::up(&db, None).await?;
    temps_migrations::backfill_error_group_short_ids(&db).await?;
    let renumbered = read(numbers().await?)?;
    assert_eq!(renumbered.len(), 8);
    assert!(renumbered.contains(&("shop".to_string(), "after downgrade".to_string(), 5)));
    Ok(())
}

#[tokio::test]
async fn test_error_release_order_backfill_takes_the_deployment_time_of_a_deployed_release(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping error release deployment backfill test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping error release deployment backfill test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let steps = steps_back_to("m20261209_000003_error_release_order");
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;

    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;
    db.execute_unprepared(&format!(
        "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         VALUES ('production', 'production', 'prod-shop', 'prod.example.test', '[]', now(), now(), {project})"
    ))
    .await?;
    // Two deployments of the same commit, 30 and 20 minutes ago; its release
    // was first seen an hour ago, before either, as when it was named as a fix.
    for (slug, minutes_ago) in [("deploy-a", 30), ("deploy-b", 20)] {
        db.execute_unprepared(&format!(
            "INSERT INTO deployments (project_id, environment_id, created_at, updated_at, ready_at, \
                                      slug, state, metadata, commit_sha) \
             SELECT {project}, e.id, now() - interval '{minutes_ago} minutes', now(), now(), \
                    '{slug}', 'completed', '{{}}'::json, 'abc1234' \
             FROM environments e WHERE e.project_id = {project}"
        ))
        .await?;
    }
    db.execute_unprepared(&format!(
        "INSERT INTO error_releases (project_id, version, released_at, first_seen_at) \
         VALUES ({project}, 'abc1234', now() - interval '60 minutes', now() - interval '60 minutes')"
    ))
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let untouched: bool = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT NOT ordered_by_deployment AND semver IS NULL AS untouched \
             FROM error_releases WHERE version = 'abc1234'"
                .to_string(),
        ))
        .await?
        .expect("release exists")
        .try_get("", "untouched")?;
    assert!(untouched, "the migration rewrites no existing release");

    // Another server mid-batch holds the upgrade's lock: this one leaves the
    // work to it instead of waiting or failing.
    let holder = db.begin().await?;
    holder
        .execute_unprepared(
            "SELECT pg_advisory_xact_lock(hashtext('temps:error-release-order-backfill'))",
        )
        .await?;
    assert_eq!(
        temps_migrations::release_order_batch(&db).await?,
        temps_migrations::Batch::Busy
    );
    holder.rollback().await?;

    temps_migrations::backfill_error_release_order(&db).await?;
    // Run again, as on the next boot: the finished backfill left no marker.
    temps_migrations::backfill_error_release_order(&db).await?;
    // A server that saw the cursor table before this one dropped it finds
    // the work done instead of failing on the missing table.
    assert_eq!(
        temps_migrations::release_order_batch(&db).await?,
        temps_migrations::Batch::Finished
    );
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT r.ordered_by_deployment, r.released_at = d.created_at AS deployment_time, \
                    r.deployment_id = d.id AS first_deployment \
             FROM error_releases r \
             JOIN deployments d ON d.slug = 'deploy-a' \
             WHERE r.version = 'abc1234'"
                .to_string(),
        ))
        .await?
        .expect("release exists");
    assert!(row.try_get::<bool>("", "ordered_by_deployment")?);
    assert!(
        row.try_get::<bool>("", "deployment_time")?,
        "a release ordered by its deployment takes the first deployment's time, \
         not the time it was first seen"
    );
    assert!(row.try_get::<bool>("", "first_deployment")?);
    Ok(())
}

#[tokio::test]
async fn test_error_release_order_backfills_semver_and_compares_releases() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping error release order migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping error release order migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000003_error_release_order";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;

    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;
    // Seen newest version first, so first-seen order and version order disagree.
    for (version, minutes_ago) in [
        ("2.0.0", 50),
        ("1.9.7", 40),
        ("2.0.0-rc.1", 30),
        ("web@v1.2.3+build.7", 20),
        ("not-a-version", 10),
    ] {
        db.execute_unprepared(&format!(
            "INSERT INTO error_releases (project_id, version, released_at, first_seen_at) \
             VALUES ({project}, '{version}', now() - interval '{minutes_ago} minutes', now())"
        ))
        .await?;
    }

    Migrator::up(&db, Some(1)).await?;
    temps_migrations::backfill_error_release_order(&db).await?;
    let parsed = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT version, package, semver, semver_pre, ordered_by_deployment \
             FROM error_releases ORDER BY id"
                .to_string(),
        ))
        .await?
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "version")?,
                row.try_get::<Option<String>>("", "package")?,
                row.try_get::<Option<Vec<i32>>>("", "semver")?,
                row.try_get::<Option<String>>("", "semver_pre")?,
                row.try_get::<bool>("", "ordered_by_deployment")?,
            ))
        })
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()?;
    assert_eq!(
        parsed,
        vec![
            ("2.0.0".into(), None, Some(vec![2, 0, 0, 1]), None, false),
            ("1.9.7".into(), None, Some(vec![1, 9, 7, 1]), None, false),
            (
                "2.0.0-rc.1".into(),
                None,
                Some(vec![2, 0, 0, 0]),
                Some("rc.1".into()),
                false
            ),
            (
                "web@v1.2.3+build.7".into(),
                Some("web".into()),
                Some(vec![1, 2, 3, 1]),
                None,
                false
            ),
            ("not-a-version".into(), None, None, None, false),
        ],
        "existing rows are backfilled"
    );

    let cmp = |a: &str, b: &str| {
        let sql = format!(
            "SELECT error_release_cmp(a, b) AS cmp FROM error_releases a, error_releases b \
             WHERE a.version = '{a}' AND b.version = '{b}'"
        );
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                sql,
            ))
            .await?
            .expect("both releases exist")
            .try_get::<i32>("", "cmp")
        }
    };
    assert_eq!(
        cmp("1.9.7", "2.0.0").await?,
        -1,
        "by version, not first seen"
    );
    assert_eq!(cmp("2.0.0", "1.9.7").await?, 1);
    assert_eq!(
        cmp("2.0.0-rc.1", "2.0.0").await?,
        -1,
        "a pre-release is older"
    );
    assert_eq!(cmp("2.0.0", "2.0.0").await?, 0);
    assert_eq!(
        cmp("web@v1.2.3+build.7", "2.0.0").await?,
        1,
        "another package compares by first seen"
    );
    assert_eq!(
        cmp("not-a-version", "1.9.7").await?,
        1,
        "so does a non-version"
    );

    // A release inserted after the migration is parsed by the trigger.
    db.execute_unprepared(&format!(
        "INSERT INTO error_releases (project_id, version, released_at, first_seen_at) \
         VALUES ({project}, '1.10.0', now(), now())"
    ))
    .await?;
    assert_eq!(cmp("1.10.0", "2.0.0").await?, -1);
    assert_eq!(cmp("1.10.0", "1.9.7").await?, 1, "numeric, not text, order");

    // Pre-releases of one version follow semantic version precedence.
    for version in [
        "2.0.0-rc.2",
        "2.0.0-rc.10",
        "2.0.0-alpha",
        "2.0.0-alpha.1",
        "2.0.0-beta.2",
        "2.0.0-1",
    ] {
        db.execute_unprepared(&format!(
            "INSERT INTO error_releases (project_id, version, released_at, first_seen_at) \
             VALUES ({project}, '{version}', now(), now())"
        ))
        .await?;
    }
    assert_eq!(
        cmp("2.0.0-rc.2", "2.0.0-rc.10").await?,
        -1,
        "rc.2 before rc.10"
    );
    assert_eq!(cmp("2.0.0-rc.10", "2.0.0-rc.2").await?, 1);
    assert_eq!(cmp("2.0.0-rc.1", "2.0.0-rc.2").await?, -1);
    assert_eq!(
        cmp("2.0.0-alpha", "2.0.0-alpha.1").await?,
        -1,
        "a shorter prefix first"
    );
    assert_eq!(cmp("2.0.0-alpha.1", "2.0.0-beta.2").await?, -1);
    assert_eq!(
        cmp("2.0.0-1", "2.0.0-alpha").await?,
        -1,
        "numbers before text"
    );
    assert_eq!(
        cmp("2.0.0-rc.10", "2.0.0").await?,
        -1,
        "every pre-release before the release"
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.columns WHERE table_name = 'error_releases' \
             AND column_name IN ('ordered_by_deployment', 'package', 'semver', 'semver_pre')"
                .to_string(),
        ))
        .await?;
    assert!(
        columns.is_empty(),
        "the ordering columns are gone after down"
    );
    db.execute_unprepared(&format!(
        "INSERT INTO error_releases (project_id, version, released_at, first_seen_at) \
         VALUES ({project}, '3.0.0', now(), now())"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    assert_eq!(cmp("3.0.0", "2.0.0").await?, 1);
    Ok(())
}

#[tokio::test]
async fn test_performance_detection_thresholds_default_and_are_checked() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping performance thresholds migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping performance thresholds migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000004_performance_detection_thresholds";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;

    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;
    db.execute_unprepared(&format!(
        "INSERT INTO error_project_settings (project_id, auto_resolve_after_hours) \
         VALUES ({project}, 24)"
    ))
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT auto_resolve_after_hours, n_plus_one_min_repeats, n_plus_one_min_total_ms \
                 FROM error_project_settings WHERE project_id = {project}"
            ),
        ))
        .await?
        .expect("settings row");
    assert_eq!(
        row.try_get::<Option<i32>>("", "auto_resolve_after_hours")?,
        Some(24)
    );
    assert_eq!(row.try_get::<i32>("", "n_plus_one_min_repeats")?, 5);
    assert_eq!(row.try_get::<i32>("", "n_plus_one_min_total_ms")?, 50);
    for invalid in [
        "n_plus_one_min_repeats = 1",
        "n_plus_one_min_repeats = 101",
        "n_plus_one_min_total_ms = -1",
        "n_plus_one_min_total_ms = 60001",
    ] {
        assert!(
            db.execute_unprepared(&format!(
                "UPDATE error_project_settings SET {invalid} WHERE project_id = {project}"
            ))
            .await
            .is_err(),
            "{invalid} is refused"
        );
    }

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.columns WHERE table_name = 'error_project_settings' \
             AND column_name IN ('n_plus_one_min_repeats', 'n_plus_one_min_total_ms')"
                .to_string(),
        ))
        .await?;
    assert!(
        columns.is_empty(),
        "the threshold columns are gone after down"
    );
    Migrator::up(&db, None).await?;
    Ok(())
}

#[tokio::test]
async fn test_dsn_forwarding_column_is_added_and_removed() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping DSN forwarding migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping DSN forwarding migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000005_dsn_forwarding";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let column = || {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_name = 'project_dsns' AND column_name = 'forward_dsn_encrypted'"
                .to_string(),
        ))
    };
    assert!(column().await?.is_empty());
    Migrator::up(&db, Some(1)).await?;
    let rows = column().await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].try_get::<String>("", "is_nullable")?,
        "YES",
        "off by default"
    );
    Migrator::down(&db, Some(1)).await?;
    assert!(column().await?.is_empty(), "the column is gone after down");
    Migrator::up(&db, None).await?;
    Ok(())
}

#[tokio::test]
async fn test_error_issue_automation_columns_default_off_and_are_checked() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping issue automation migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping issue automation migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000006_error_issue_automation";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;

    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;
    db.execute_unprepared(&format!(
        "INSERT INTO error_project_settings (project_id, auto_resolve_after_hours) \
         VALUES ({project}, 24);
         INSERT INTO error_alert_rules (project_id, name, trigger_type, trigger_config, \
             notification_priority, cooldown_minutes, enabled, created_at, updated_at) \
         VALUES ({project}, 'New issue', 'new_issue', '{{}}', 'High', 30, TRUE, now(), now());"
    ))
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let rule = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT open_issue, min_event_count, min_level FROM error_alert_rules \
                 WHERE project_id = {project}"
            ),
        ))
        .await?
        .expect("rule row");
    assert!(!rule.try_get::<bool>("", "open_issue")?, "off by default");
    assert_eq!(rule.try_get::<Option<i32>>("", "min_event_count")?, None);
    assert_eq!(rule.try_get::<Option<String>>("", "min_level")?, None);
    let settings = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "SELECT issue_title_prefix, cardinality(issue_labels) AS labels, \
                        issue_body_footer \
                 FROM error_project_settings WHERE project_id = {project}"
            ),
        ))
        .await?
        .expect("settings row");
    assert_eq!(
        settings.try_get::<Option<String>>("", "issue_title_prefix")?,
        None
    );
    assert_eq!(settings.try_get::<i32>("", "labels")?, 0);
    for invalid in ["min_event_count = 0", "min_level = 'loud'"] {
        assert!(
            db.execute_unprepared(&format!(
                "UPDATE error_alert_rules SET {invalid} WHERE project_id = {project}"
            ))
            .await
            .is_err(),
            "{invalid} is refused"
        );
    }
    db.execute_unprepared(&format!(
        "UPDATE error_alert_rules SET open_issue = TRUE, min_event_count = 10, \
         min_level = 'warning' WHERE project_id = {project}"
    ))
    .await?;

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.columns \
             WHERE (table_name = 'error_alert_rules' \
                    AND column_name IN ('open_issue', 'min_event_count', 'min_level')) \
                OR (table_name = 'error_project_settings' \
                    AND column_name IN ('issue_title_prefix', 'issue_labels', 'issue_body_footer'))"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "the columns are gone after down");
    Migrator::up(&db, None).await?;
    Ok(())
}

#[tokio::test]
async fn test_proguard_mappings_table_is_unique_per_project_and_uuid() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping ProGuard mappings migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping ProGuard mappings migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000007_proguard_mappings";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;

    Migrator::up(&db, Some(1)).await?;
    let insert = |size: i64| {
        format!(
            "INSERT INTO proguard_mappings (project_id, uuid, data, size_bytes, checksum) \
             VALUES ({project}, '5b3c1f0e-8d2a-4e61-9c7b-2a4f6e8d0c13', 'a.B -> a:', {size}, 'x')"
        )
    };
    db.execute_unprepared(&insert(9)).await?;
    assert!(
        db.execute_unprepared(&insert(9)).await.is_err(),
        "one mapping per project and UUID"
    );
    assert!(
        db.execute_unprepared(&insert(0)).await.is_err(),
        "an empty mapping is refused"
    );
    // Deleting the project deletes its mappings.
    db.execute_unprepared(&format!("DELETE FROM projects WHERE id = {project}"))
        .await?;
    let left = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM proguard_mappings".to_string(),
        ))
        .await?
        .expect("count");
    assert_eq!(left.try_get::<i64>("", "n")?, 0);

    Migrator::down(&db, Some(1)).await?;
    let tables = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.tables WHERE table_name = 'proguard_mappings'"
                .to_string(),
        ))
        .await?;
    assert!(tables.is_empty(), "the table is gone after down");
    Migrator::up(&db, None).await?;
    Ok(())
}

#[tokio::test]
async fn test_error_issue_claims_allow_one_claim_per_group() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping error issue claims migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping error issue claims migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000008_error_issue_claims";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;
    let group: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!(
                "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, \
                 status, project_id, created_at, updated_at) \
                 VALUES ('TypeError', 'TypeError', now(), now(), 1, 'unresolved', {project}, \
                 now(), now()) RETURNING id"
            ),
        ))
        .await?
        .expect("inserted group")
        .try_get("", "id")?;

    Migrator::up(&db, Some(1)).await?;
    let claim = format!(
        "INSERT INTO error_group_issue_claims (project_id, error_group_id) \
         VALUES ({project}, {group})"
    );
    db.execute_unprepared(&claim).await?;
    assert!(
        db.execute_unprepared(&claim).await.is_err(),
        "one claim per project and group"
    );
    // Deleting the group deletes its claim.
    db.execute_unprepared(&format!("DELETE FROM error_groups WHERE id = {group}"))
        .await?;
    let left = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM error_group_issue_claims".to_string(),
        ))
        .await?
        .expect("count");
    assert_eq!(left.try_get::<i64>("", "n")?, 0);

    Migrator::down(&db, Some(1)).await?;
    let tables = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.tables \
             WHERE table_name = 'error_group_issue_claims'"
                .to_string(),
        ))
        .await?;
    assert!(tables.is_empty(), "the table is gone after down");
    Migrator::up(&db, None).await?;
    Ok(())
}

/// The stopped-sandbox retention's clock starts when the migration runs, so
/// sandboxes existing at the upgrade get a full period from it; `down`
/// removes the table, and up again starts the clock afresh.
#[tokio::test]
async fn test_sandbox_retention_clock_starts_at_the_upgrade_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261206_000001_create_sandbox_retention_clock";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping sandbox retention clock migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    assert!(!table_exists(&db, "sandbox_retention_clock").await?);

    let before = database_clock(&db).await?;
    Migrator::up(&db, None).await?;
    let after = database_clock(&db).await?;
    let row = db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS rows, \
             bool_and(started_at BETWEEN $1::timestamptz AND $2::timestamptz) AS during_up \
             FROM sandbox_retention_clock",
            [before.clone().into(), after.clone().into()],
        ))
        .await?
        .expect("the clock");
    assert_eq!(row.try_get::<i64>("", "rows")?, 1, "one row");
    assert!(
        row.try_get::<bool>("", "during_up")?,
        "the clock starts while the migration runs, between {before} and {after}"
    );
    assert!(
        db.execute_unprepared("INSERT INTO sandbox_retention_clock (id) VALUES (2)")
            .await
            .is_err(),
        "a second row is refused"
    );

    roll_back_through(&db, MIGRATION).await?;
    assert!(!table_exists(&db, "sandbox_retention_clock").await?);
    Ok(())
}

/// The database's wall clock, as text Postgres reads back exactly.
async fn database_clock(db: &DatabaseConnection) -> anyhow::Result<String> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT clock_timestamp()::text AS at",
        ))
        .await?
        .expect("clock_timestamp returns one row");
    Ok(row.try_get::<String>("", "at")?)
}

// ---------------------------------------------------------------------------
// m20261206_000002 — reachability_transitions + status_page_monitors.counts_unreachable
// ---------------------------------------------------------------------------

/// `(display_name, counts_unreachable)` of every status page component.
async fn components_counting_unreachable(
    db: &DatabaseConnection,
) -> anyhow::Result<Vec<(String, bool)>> {
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT display_name, counts_unreachable FROM status_page_monitors \
             ORDER BY display_name"
                .to_string(),
        ))
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "display_name")?,
                row.try_get::<bool>("", "counts_unreachable")?,
            ))
        })
        .collect()
}

/// A public status page must not turn green on upgrade: the components that
/// showed a broken route as an outage (managed environment monitors, which
/// probed the address visitors use) keep doing so, and nothing else starts.
#[tokio::test]
async fn test_address_reachability_status_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_address_reachability_status_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261206_000002_address_reachability_status";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists_in_db(&db, "reachability_transitions").await?);
    assert!(!column_exists(&db, "status_page_monitors", "counts_unreachable").await?);

    // An install with a status page of three components: the managed monitor
    // of an environment, a monitor of the same environment created by hand,
    // and a monitor of something outside Temps.
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug) \
         VALUES ('Shop', '', '', '.', 'main', 'nodejs', now(), now(), 'reach-test'); \
         INSERT INTO environments \
         (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'reach-test-production', '', '[]', now(), now(), id \
         FROM projects WHERE slug = 'reach-test'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, \
          is_managed, check_kind, created_at, updated_at) \
         SELECT project_id, id, 'production Monitor', 'web', 60, true, true, 'environment', now(), now() \
         FROM environments WHERE subdomain = 'reach-test-production'; \
         INSERT INTO status_monitors \
         (project_id, environment_id, name, monitor_type, check_interval_seconds, is_active, \
          is_managed, check_kind, created_at, updated_at) \
         SELECT project_id, id, 'Readiness', 'web', 60, true, false, 'environment', now(), now() \
         FROM environments WHERE subdomain = 'reach-test-production'; \
         INSERT INTO status_monitors \
         (project_id, name, monitor_type, check_interval_seconds, is_active, is_managed, \
          check_kind, target, check_spec, created_at, updated_at) \
         SELECT id, 'Payments API', 'web', 60, true, false, 'http', 'https://api.example.com/health', \
                '{}'::jsonb, now(), now() \
         FROM projects WHERE slug = 'reach-test'; \
         INSERT INTO status_pages (slug, title) VALUES ('reach-test-page', 'Example status'); \
         INSERT INTO status_page_monitors (status_page_id, monitor_id, display_name, position) \
         SELECT p.id, m.id, m.name, 0 FROM status_pages p, status_monitors m \
         WHERE p.slug = 'reach-test-page'",
    )
    .await?;

    let after_upgrade = vec![
        ("Payments API".to_string(), false),
        ("Readiness".to_string(), false),
        ("production Monitor".to_string(), true),
    ];

    // Up.
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "reachability_transitions").await?);
    assert_eq!(components_counting_unreachable(&db).await?, after_upgrade);

    // The table records a change, refuses a state it does not know, and goes
    // with its environment.
    db.execute_unprepared(
        "INSERT INTO reachability_transitions (environment_id, address, from_state, state, reason) \
         SELECT id, 'shop.example.com', NULL, 'reachable', 'Answers.' \
         FROM environments WHERE subdomain = 'reach-test-production'",
    )
    .await?;
    let unknown_state = db
        .execute_unprepared(
            "INSERT INTO reachability_transitions (environment_id, address, state, reason) \
             SELECT id, 'shop.example.com', 'checking', 'Not judged yet.' \
             FROM environments WHERE subdomain = 'reach-test-production'",
        )
        .await;
    assert!(
        unknown_state.is_err(),
        "only a settled state is a transition"
    );

    // An owner turns it off; a component added later starts off at the
    // column's default (the service decides for new components).
    db.execute_unprepared(
        "UPDATE status_page_monitors SET counts_unreachable = false \
         WHERE display_name = 'production Monitor'",
    )
    .await?;

    // Down. Only migrations up to the target are applied here, so roll back
    // exactly one: `steps_back_to` counts from the newest registered
    // migration and would also undo the one before the target as soon as a
    // later migration exists.
    Migrator::down(&db, Some(1)).await?;
    assert!(!table_exists_in_db(&db, "reachability_transitions").await?);
    assert!(!column_exists(&db, "status_page_monitors", "counts_unreachable").await?);

    // Up again: the same answer as the first time, from the same rows.
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(components_counting_unreachable(&db).await?, after_upgrade);
    let transitions = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS n FROM reachability_transitions".to_string(),
        ))
        .await?
        .expect("count returns one row");
    assert_eq!(transitions.try_get::<i64>("", "n")?, 0);

    // Deleting the environment takes its transitions with it.
    db.execute_unprepared(
        "INSERT INTO reachability_transitions (environment_id, address, from_state, state, reason) \
         SELECT id, 'shop.example.com', NULL, 'not_reachable', 'No DNS record.' \
         FROM environments WHERE subdomain = 'reach-test-production'; \
         DELETE FROM environments WHERE subdomain = 'reach-test-production'",
    )
    .await?;
    let transitions = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS n FROM reachability_transitions".to_string(),
        ))
        .await?
        .expect("count returns one row");
    assert_eq!(
        transitions.try_get::<i64>("", "n")?,
        0,
        "transitions go with their environment"
    );

    Ok(())
}

/// `reachability_transitions.extent` is added empty: what was recorded before
/// says nothing about it, so no alarm can follow from the upgrade alone. It
/// takes the known values only, and `down` removes it and keeps the history.
#[tokio::test]
async fn test_reachability_transition_extent_starts_empty_and_reverses() -> anyhow::Result<()> {
    let container =
        start_pg_container!("test_reachability_transition_extent_starts_empty_and_reverses");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261228_000002_reachability_transition_extent";
    let before = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(before as u32)).await?;
    db.execute_unprepared(
        "INSERT INTO projects \
         (name, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at, slug) \
         VALUES ('Shop', '', '', '.', 'main', 'nodejs', now(), now(), 'extent-test'); \
         INSERT INTO environments \
         (name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         SELECT 'production', 'production', 'extent-test-production', '', '[]', now(), now(), id \
         FROM projects WHERE slug = 'extent-test'; \
         INSERT INTO reachability_transitions (environment_id, address, way_in, state, reason) \
         SELECT id, 'shop.example.com', 'tunnel:edge', 'reachable', 'Answers.' \
         FROM environments WHERE subdomain = 'extent-test-production'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let count = |filter: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT COUNT(*) AS n FROM reachability_transitions WHERE {filter}"),
            ))
            .await?
            .expect("count returns one row")
            .try_get::<i64>("", "n")
        }
    };
    assert_eq!(count("extent IS NULL").await?, 1);
    db.execute_unprepared("UPDATE reachability_transitions SET extent = 'internet'")
        .await?;
    assert!(
        db.execute_unprepared("UPDATE reachability_transitions SET extent = 'galaxy'")
            .await
            .is_err(),
        "only a known extent is stored"
    );

    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "reachability_transitions", "extent").await?);
    assert_eq!(count("true").await?, 1, "the history stays");
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(count("extent IS NULL").await?, 1);
    Ok(())
}

/// `error_groups.status_changed_at` is added empty, so no existing group
/// looks changed by hand, and `down` removes it.
#[tokio::test]
async fn test_error_group_status_changed_at_starts_empty_and_reverses() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "Skipping error group status_changed_at migration test: external database configured"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping error group status_changed_at migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000009_error_group_status_changed_at";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let project: i32 = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
             VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id"
                .to_string(),
        ))
        .await?
        .expect("inserted project")
        .try_get("", "id")?;
    db.execute_unprepared(&format!(
        "INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, \
         status, project_id, created_at, updated_at) \
         VALUES ('TypeError', 'TypeError', now(), now(), 1, 'unresolved', {project}, now(), now())"
    ))
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let changed = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM error_groups WHERE status_changed_at IS NOT NULL"
                .to_string(),
        ))
        .await?
        .expect("count");
    assert_eq!(
        changed.try_get::<i64>("", "n")?,
        0,
        "no group looks changed by hand"
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'error_groups' AND column_name = 'status_changed_at'"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "the column is gone after down");
    Migrator::up(&db, None).await?;
    Ok(())
}

/// `error_alert_fires.notification_error` is added empty: an existing fire
/// keeps whether it was sent and has no reason. `down` removes it.
#[tokio::test]
async fn test_error_alert_fire_delivery_keeps_existing_fires_and_reverses() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping error alert fire delivery migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping error alert fire delivery migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261209_000010_error_alert_fire_delivery";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    db.execute_unprepared(
        "WITH project AS ( \
           INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug) \
           VALUES ('shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop') RETURNING id), \
         grp AS ( \
           INSERT INTO error_groups (title, error_type, first_seen, last_seen, total_count, \
             status, project_id, created_at, updated_at) \
           SELECT 'TypeError', 'TypeError', now(), now(), 1, 'unresolved', id, now(), now() \
           FROM project RETURNING id, project_id), \
         rule AS ( \
           INSERT INTO error_alert_rules (project_id, name, trigger_type) \
           SELECT project_id, 'new issues', 'new_issue' FROM grp RETURNING id) \
         INSERT INTO error_alert_fires (rule_id, error_group_id, notification_sent) \
         SELECT rule.id, grp.id, false FROM rule, grp",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let fire = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT notification_sent, notification_error FROM error_alert_fires".to_string(),
        ))
        .await?
        .expect("the fire");
    assert!(!fire.try_get::<bool>("", "notification_sent")?);
    assert_eq!(
        fire.try_get::<Option<String>>("", "notification_error")?,
        None
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'error_alert_fires' AND column_name = 'notification_error'"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "the column is gone after down");
    Migrator::up(&db, None).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// m20261206_000003 — orphaned_service_containers
// ---------------------------------------------------------------------------

/// Rows of `orphaned_service_containers`.
async fn orphaned_container_count(db: &DatabaseConnection) -> anyhow::Result<i64> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS n FROM orphaned_service_containers".to_string(),
        ))
        .await?
        .expect("count returns one row");
    Ok(row.try_get::<i64>("", "n")?)
}

/// A container a removal left on a lost node is recorded once per node and
/// name, and goes with its node: deleting the node is never blocked by it.
#[tokio::test]
async fn test_orphaned_service_containers_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_orphaned_service_containers_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261206_000003_create_orphaned_service_containers";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!table_exists_in_db(&db, "orphaned_service_containers").await?);

    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "orphaned_service_containers").await?);
    assert_eq!(
        orphaned_container_count(&db).await?,
        0,
        "nothing to backfill"
    );

    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
         labels, capacity) \
         VALUES ('gone', 'h-gone', '127.0.0.9', '10.0.0.9', 'worker', 'offline', '{}', '{}'); \
         INSERT INTO orphaned_service_containers (node_id, container_name) \
         SELECT id, 'postgres-orders-3' FROM nodes WHERE name = 'gone'",
    )
    .await?;
    assert_eq!(orphaned_container_count(&db).await?, 1);
    // Once per node and container name.
    assert!(db
        .execute_unprepared(
            "INSERT INTO orphaned_service_containers (node_id, container_name) \
             SELECT id, 'postgres-orders-3' FROM nodes WHERE name = 'gone'",
        )
        .await
        .is_err());
    // Deleting the node takes its records with it.
    db.execute_unprepared("DELETE FROM nodes WHERE name = 'gone'")
        .await?;
    assert_eq!(orphaned_container_count(&db).await?, 0);

    roll_back_through(&db, target).await?;
    assert!(!table_exists_in_db(&db, "orphaned_service_containers").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists_in_db(&db, "orphaned_service_containers").await?);
    Ok(())
}

/// Restores from before the upgrade have nothing left to do; `down` drops only
/// what was remembered.
#[tokio::test]
async fn test_restore_login_rules_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_restore_login_rules_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261230_000010_restore_login_rules";
    let before = Migrator::migrations().len() as u32 - steps_back_to(target);
    Migrator::up(&db, Some(before)).await?;
    assert!(!column_exists(&db, "restore_runs", "login_rules").await?);
    db.execute_unprepared(
        "INSERT INTO users (name, email, email_verified) \
         VALUES ('Tester', 'tester@example.com', true); \
         INSERT INTO external_services (name, service_type, status, created_at, updated_at) \
         VALUES ('orders', 'postgres', 'running', now(), now()); \
         INSERT INTO restore_runs (source_service_id, mode, status, phase, log_id, created_by) \
         SELECT s.id, 'in_place', 'failed', 'failed', 'log-1', u.id \
         FROM external_services s, users u",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let count = |condition: &'static str| {
        let sql = format!("SELECT COUNT(*) AS n FROM restore_runs WHERE {condition}");
        let statement = sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres, sql);
        let db = &db;
        async move {
            let row = db.query_one(statement).await?.expect("count returns a row");
            anyhow::Ok(row.try_get::<i64>("", "n")?)
        }
    };
    assert_eq!(count("login_rules IS NULL").await?, 1);
    for (state, accepted) in [("removed", true), ("not_rebuilt", true), ("other", false)] {
        let update = format!("UPDATE restore_runs SET login_rules = '{state}'");
        assert_eq!(
            db.execute_unprepared(&update).await.is_ok(),
            accepted,
            "{state}"
        );
    }
    assert_eq!(count("login_rules = 'not_rebuilt'").await?, 1);

    roll_back_through(&db, target).await?;
    assert!(!column_exists(&db, "restore_runs", "login_rules").await?);
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(count("login_rules IS NULL").await?, 1);
    Ok(())
}

/// A clean-up recorded before the container's ID was kept has none after the
/// upgrade and stays pending; `down` drops the ID and keeps the clean-ups.
#[tokio::test]
async fn test_orphaned_container_identity_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_orphaned_container_identity_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261228_000003_orphaned_container_identity";
    let table = "orphaned_service_containers";
    let before = Migrator::migrations().len() as u32 - steps_back_to(target);
    Migrator::up(&db, Some(before)).await?;
    assert!(!column_exists(&db, table, "container_id").await?);
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address, role, status, \
         labels, capacity) \
         VALUES ('gone', 'h-gone', '127.0.0.9', '10.0.0.9', 'worker', 'offline', '{}', '{}'); \
         INSERT INTO orphaned_service_containers (node_id, container_name) \
         SELECT id, 'postgres-orders-3' FROM nodes WHERE name = 'gone'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    db.execute_unprepared(
        "INSERT INTO orphaned_service_containers (node_id, container_name, container_id) \
         SELECT id, 'postgres-orders-4', '01d0' FROM nodes WHERE name = 'gone'",
    )
    .await?;
    let ids = || async {
        let rows = db
            .query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT container_id FROM orphaned_service_containers ORDER BY container_name"
                    .to_string(),
            ))
            .await?;
        rows.iter()
            .map(|row| row.try_get::<Option<String>>("", "container_id"))
            .collect::<Result<Vec<_>, _>>()
    };
    assert_eq!(ids().await?, [None, Some("01d0".to_string())]);

    roll_back_through(&db, target).await?;
    assert!(!column_exists(&db, table, "container_id").await?);
    assert_eq!(orphaned_container_count(&db).await?, 2);

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(ids().await?, [None, None]);
    Ok(())
}

/// A deployment token can belong to a sandbox: marking the sandbox
/// destroyed revokes its tokens and no other, deleting it removes them,
/// and `down` drops the column and the trigger.
#[tokio::test]
async fn test_deployment_tokens_follow_their_sandbox_and_reverse() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261206_000004_link_deployment_tokens_to_sandboxes";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping sandbox deployment token migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    assert!(column_exists(&db, "deployment_tokens", "sandbox_id").await?);

    db.execute_unprepared(
        "INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,\
         created_at,updated_at) VALUES (9601,'Token test','repo','owner','/','main','nodejs',\
         'token-test',now(),now());
         INSERT INTO sandboxes (id,public_id,name,project_id,status) VALUES \
         (9601,'sbx_token_one','one',9601,'running'),(9602,'sbx_token_two','two',9601,'running');
         INSERT INTO deployment_tokens (id,project_id,name,token_hash,token_prefix,permissions,\
         is_active,sandbox_id,created_at,updated_at) VALUES \
         (9601,9601,'Workspace one','h1','dt_one','[\"*\"]',true,9601,now(),now()),\
         (9602,9601,'Workspace two','h2','dt_two','[\"*\"]',true,9602,now(),now()),\
         (9603,9601,'Deploy','h3','dt_dep','[\"*\"]',true,NULL,now(),now());",
    )
    .await?;

    db.execute_unprepared("UPDATE sandboxes SET status = 'paused' WHERE id = 9601")
        .await?;
    assert_eq!(active_unexpired_tokens(&db).await?, vec![9601, 9602, 9603]);
    db.execute_unprepared("UPDATE sandboxes SET status = 'destroyed' WHERE id = 9601")
        .await?;
    assert_eq!(
        active_unexpired_tokens(&db).await?,
        vec![9602, 9603],
        "only the destroyed sandbox's token is revoked"
    );
    db.execute_unprepared("DELETE FROM sandboxes WHERE id = 9602")
        .await?;
    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS count FROM deployment_tokens WHERE id = 9602",
        ))
        .await?
        .expect("count row");
    assert_eq!(remaining.try_get::<i64>("", "count")?, 0);

    // A workspace still running when the migration is rolled back.
    db.execute_unprepared(
        "INSERT INTO sandboxes (id,public_id,name,project_id,status) \
         VALUES (9604,'sbx_token_four','four',9601,'running');
         INSERT INTO deployment_tokens (id,project_id,name,token_hash,token_prefix,permissions,\
         is_active,sandbox_id,created_at,updated_at) VALUES \
         (9604,9601,'Workspace four','h4','dt_four','[\"*\"]',true,9604,now(),now());",
    )
    .await?;
    assert_eq!(active_unexpired_tokens(&db).await?, vec![9603, 9604]);

    Migrator::down(&db, Some(steps_back_to(MIGRATION))).await?;
    assert!(!column_exists(&db, "deployment_tokens", "sandbox_id").await?);
    assert_eq!(
        active_unexpired_tokens(&db).await?,
        vec![9603],
        "a live workspace's token is revoked before it loses its owner; a deployment's is kept"
    );
    db.execute_unprepared(
        "INSERT INTO sandboxes (id,public_id,name,project_id,status) \
         VALUES (9603,'sbx_token_three','three',9601,'running');
         UPDATE sandboxes SET status = 'destroyed' WHERE id = 9603;",
    )
    .await
    .map_err(|error| anyhow::anyhow!("no trigger is left behind: {error}"))?;
    assert_eq!(active_unexpired_tokens(&db).await?, vec![9603]);

    Migrator::up(&db, None).await?;
    assert!(column_exists(&db, "deployment_tokens", "sandbox_id").await?);
    Ok(())
}

/// The ids of the deployment tokens neither revoked nor expired.
async fn active_unexpired_tokens(db: &DatabaseConnection) -> anyhow::Result<Vec<i32>> {
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM deployment_tokens WHERE is_active AND expires_at IS NULL ORDER BY id",
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get::<i32>("", "id"))
        .collect::<Result<Vec<_>, _>>()?)
}

/// F-ha-18: `service_members.monitor_dropped_at` is added nullable, so a
/// member existing at the upgrade reads as never dropped, and `down`
/// removes it.
#[tokio::test]
async fn test_service_member_monitor_dropped_at_migration_up_down_up() -> anyhow::Result<()> {
    let container =
        start_pg_container!("test_service_member_monitor_dropped_at_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261207_000001_service_member_monitor_dropped_at";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!column_exists(&db, "service_members", "monitor_dropped_at").await?);
    db.execute_unprepared(
        "INSERT INTO external_services \
         (name, service_type, status, topology, created_at, updated_at) \
         VALUES ('orders-ha', 'postgres', 'running', 'cluster', now(), now()); \
         INSERT INTO service_members \
         (service_id, role, container_name, status, ordinal, created_at, updated_at) \
         SELECT id, 'replica', 'orders-ha-1', 'unreachable', 1, now(), now() \
         FROM external_services WHERE name = 'orders-ha'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "service_members", "monitor_dropped_at").await?);
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM service_members WHERE monitor_dropped_at IS NULL"
                .to_string(),
        ))
        .await?
        .expect("count returns one row");
    assert_eq!(
        row.try_get::<i64>("", "n")?,
        1,
        "an existing member reads as never dropped"
    );
    db.execute_unprepared("UPDATE service_members SET monitor_dropped_at = now()")
        .await?;

    roll_back_through(&db, target).await?;
    assert!(!column_exists(&db, "service_members", "monitor_dropped_at").await?);
    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "service_members", "monitor_dropped_at").await?);
    Ok(())
}

/// `teams.project_id` and `project_creators`: existing teams stay ordinary,
/// creators are backfilled from the earliest `PROJECT_CREATED` audit row of
/// a live project and user (a malformed payload is skipped, not fatal), and
/// `down` drops both without touching the teams.
#[tokio::test]
async fn test_project_direct_access_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_project_direct_access_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261207_000002_project_direct_access";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    assert!(!column_exists(&db, "teams", "project_id").await?);

    db.execute_unprepared(
        "INSERT INTO users (id, name, email, created_at, updated_at) VALUES \
           (9701, 'First', 'first@example.test', now(), now()), \
           (9702, 'Second', 'second@example.test', now(), now()); \
         INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, preset, \
           slug, created_at, updated_at) VALUES \
           (9711, 'One', 'repo', 'owner', '/', 'main', 'nodejs', 'one', now(), now()), \
           (9712, 'Two', 'repo', 'owner', '/', 'main', 'nodejs', 'two', now(), now()), \
           (9713, 'Three', 'repo', 'owner', '/', 'main', 'nodejs', 'three', now(), now()); \
         INSERT INTO audit_logs (user_id, user_agent, operation_type, audit_date, created_at, data) \
         VALUES \
           (9701, 'test', 'PROJECT_CREATED', now() - interval '2 days', now() - interval '2 days', \
            '{\"context\":{\"user_id\":9701},\"project_id\":9711,\"project_name\":\"One\"}'), \
           (9702, 'test', 'PROJECT_CREATED', now() - interval '1 day', now() - interval '1 day', \
            '{\"context\":{\"user_id\":9702},\"project_id\":9711}'), \
           (9702, 'test', 'PROJECT_CREATED', now(), now(), \
            '{\"context\":{\"user_id\":9702},\"project_id\":9712}'), \
           (9701, 'test', 'PROJECT_CREATED', now(), now(), 'not json'), \
           (9701, 'test', 'PROJECT_CREATED', now(), now(), '{\"project_id\":999999}'), \
           (9701, 'test', 'PROJECT_UPDATED', now(), now(), '{\"project_id\":9713}'); \
         INSERT INTO teams (id, name, slug, created_by, created_at, updated_at) VALUES \
           (9721, 'Ops', 'ops-direct-access-test', 9701, now(), now()), \
           (9722, 'Lookalike', 'project-9712-direct-access', 9701, now(), now());",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "teams", "project_id").await?);
    let creators: Vec<(i32, i32)> = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT project_id, user_id FROM project_creators ORDER BY project_id".to_string(),
        ))
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<i32>("", "project_id")?,
                row.try_get::<i32>("", "user_id")?,
            ))
        })
        .collect::<Result<_, sea_orm::DbErr>>()?;
    assert_eq!(
        creators,
        vec![(9711, 9701), (9712, 9702)],
        "the earliest creation row wins; updates, unknown projects and bad payloads are skipped"
    );
    let team = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT project_id FROM teams WHERE id = 9721".to_string(),
        ))
        .await?
        .expect("team row");
    assert_eq!(team.try_get::<Option<i32>>("", "project_id")?, None);

    // One direct-access team per project.
    db.execute_unprepared(
        "INSERT INTO teams (id, name, slug, description, created_by, project_id, created_at, \
           updated_at) \
         VALUES (9723, 'One (direct access)', 'project-9711-direct-access', \
           'People given access to project ''one'' directly by its owners. Managed from the \
            project''s access settings.', 9701, 9711, now(), now()); \
         INSERT INTO project_team_access (project_id, team_id, role, granted_by, created_at, \
           updated_at) VALUES (9711, 9723, 'owner', 9701, now(), now());",
    )
    .await?;
    assert!(db
        .execute_unprepared(
            "INSERT INTO teams (name, slug, created_by, project_id, created_at, updated_at) \
             VALUES ('Again', 'again-9711', 9701, 9711, now(), now())",
        )
        .await
        .is_err());

    roll_back_through(&db, target).await?;
    assert!(!column_exists(&db, "teams", "project_id").await?);
    let creators_table = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('project_creators') IS NULL AS gone".to_string(),
        ))
        .await?
        .expect("one row");
    assert!(creators_table.try_get::<bool>("", "gone")?);
    let teams_left = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM teams WHERE id = 9721 OR slug = 'project-9711-direct-access'"
                .to_string(),
        ))
        .await?
        .expect("one row");
    assert_eq!(
        teams_left.try_get::<i64>("", "n")?,
        2,
        "teams survive the rollback"
    );

    Migrator::up(&db, Some(1)).await?;
    assert!(column_exists(&db, "teams", "project_id").await?);
    // The direct-access team is bound to its project again, so its members
    // stay manageable; ordinary teams, even one with a lookalike slug, are not.
    let bound: Vec<(i32, Option<i32>)> = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id, project_id FROM teams WHERE id IN (9721, 9722, 9723) ORDER BY id"
                .to_string(),
        ))
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<i32>("", "id")?,
                row.try_get::<Option<i32>>("", "project_id")?,
            ))
        })
        .collect::<Result<_, sea_orm::DbErr>>()?;
    assert_eq!(bound, vec![(9721, None), (9722, None), (9723, Some(9711))]);
    Ok(())
}

// ---------------------------------------------------------------------------
// m20261207_000003 — database_backups, database_backup_schedules, database_restores
// ---------------------------------------------------------------------------

/// Per-database backups: the three tables are created, only one backup per
/// database (and one restore per target database) may be active at a time,
/// a project's rows go with it, and `down` removes the tables.
#[tokio::test]
async fn test_create_database_backups_migration_up_down_up() -> anyhow::Result<()> {
    let container = start_pg_container!("test_create_database_backups_migration_up_down_up");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;

    let target = "m20261207_000003_create_database_backups";
    let pre_target_count = Migrator::migrations()
        .iter()
        .position(|m| m.name() == target)
        .unwrap_or_else(|| panic!("migration {target} not registered"));
    Migrator::up(&db, Some(pre_target_count as u32)).await?;
    for table in [
        "database_backups",
        "database_backup_schedules",
        "database_restores",
    ] {
        assert!(!table_exists(&db, table).await?, "{table} before up");
    }

    Migrator::up(&db, Some(1)).await?;
    for table in [
        "database_backups",
        "database_backup_schedules",
        "database_restores",
    ] {
        assert!(table_exists(&db, table).await?, "{table} after up");
    }

    db.execute_unprepared(
        "INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,\
         created_at,updated_at) VALUES (9701,'Shop','repo','owner','/','main','nodejs',\
         'shop',now(),now());
         INSERT INTO external_services (id, name, service_type, status, topology, created_at, \
         updated_at) VALUES (9701, 'shared-pg', 'postgres', 'running', 'standalone', now(), now());
         INSERT INTO database_backup_schedules (id, project_id, service_id, database_name, \
         cron_expression, retention_days) VALUES (9701, 9701, 9701, 'shop', '0 0 3 * * *', 14);
         INSERT INTO database_backups (project_id, service_id, database_name, engine, format, \
         status, trigger, schedule_id) VALUES \
         (9701, 9701, 'shop', 'postgres', 'pg_custom', 'running', 'scheduled', 9701), \
         (9701, 9701, 'shop', 'postgres', 'pg_custom', 'completed', 'manual', NULL);",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "INSERT INTO database_backups (project_id, service_id, database_name, engine, format, \
             status, trigger) VALUES (9701, 9701, 'shop', 'postgres', 'pg_custom', 'pending', \
             'manual')",
        )
        .await
        .is_err(),
        "a second active backup of the same database is refused"
    );
    db.execute_unprepared(
        "INSERT INTO database_backups (project_id, service_id, database_name, engine, format, \
         status, trigger) VALUES (9701, 9701, 'other', 'postgres', 'pg_custom', 'pending', \
         'manual');
         INSERT INTO database_restores (project_id, service_id, source_database, \
         target_database, status) VALUES (9701, 9701, 'shop', 'shop_restored', 'running');",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "INSERT INTO database_restores (project_id, service_id, source_database, \
             target_database, status) VALUES (9701, 9701, 'shop', 'shop_restored', 'pending')",
        )
        .await
        .is_err(),
        "a second active restore into the same database is refused"
    );
    assert!(
        db.execute_unprepared(
            "INSERT INTO database_backup_schedules (project_id, service_id, database_name, \
             cron_expression, retention_days) VALUES (9701, 9701, 'shop', '0 0 4 * * *', 7)",
        )
        .await
        .is_err(),
        "one schedule per project and database"
    );
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT cardinality(authorized_project_ids) AS n FROM database_backup_schedules \
             WHERE id = 9701"
                .to_string(),
        ))
        .await?
        .expect("the schedule exists");
    assert_eq!(
        row.try_get::<i32>("", "n")?,
        0,
        "a schedule authorizes no other project by default"
    );
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT pg_get_indexdef('database_backups_deleting_idx'::regclass) AS def".to_string(),
        ))
        .await?
        .expect("the abandoned-delete index exists");
    let definition = row.try_get::<String>("", "def")?;
    assert!(
        definition.contains("(deletion_claimed_at)")
            && definition.contains("WHERE ((status)::text = 'deleting'::text)"),
        "retention finds abandoned deletes through a partial index: {definition}"
    );

    db.execute_unprepared("DELETE FROM database_backup_schedules WHERE id = 9701")
        .await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM database_backups WHERE schedule_id IS NULL".to_string(),
        ))
        .await?
        .expect("count returns one row");
    assert_eq!(
        row.try_get::<i64>("", "n")?,
        3,
        "deleting a schedule keeps its backups"
    );

    db.execute_unprepared("DELETE FROM projects WHERE id = 9701")
        .await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT (SELECT count(*) FROM database_backups) + \
             (SELECT count(*) FROM database_restores) AS n"
                .to_string(),
        ))
        .await?
        .expect("count returns one row");
    assert_eq!(
        row.try_get::<i64>("", "n")?,
        0,
        "a project's rows go with it"
    );

    roll_back_through(&db, target).await?;
    for table in [
        "database_backups",
        "database_backup_schedules",
        "database_restores",
    ] {
        assert!(!table_exists(&db, table).await?, "{table} after down");
    }
    Migrator::up(&db, Some(1)).await?;
    assert!(table_exists(&db, "database_backups").await?);
    Ok(())
}

#[tokio::test]
async fn test_error_project_settings_migration_builds_no_index_on_error_groups(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping error project settings migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping error project settings migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let steps = steps_back_to("m20261209_000002_error_project_settings");
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;
    let state = || {
        db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('error_project_settings') IS NOT NULL AS settings, \
                    (SELECT count(*) FROM pg_indexes WHERE tablename = 'error_groups') AS indexes"
                .to_string(),
        ))
    };
    let before = state().await?.expect("state");
    assert!(!before.try_get::<bool>("", "settings")?);
    let indexes_before = before.try_get::<i64>("", "indexes")?;

    Migrator::up(&db, Some(1)).await?;
    let after = state().await?.expect("state");
    assert!(after.try_get::<bool>("", "settings")?);
    // A plain CREATE INDEX here would stop writes to error_groups for the
    // whole scan; the auto-resolve index is built concurrently after boot.
    assert_eq!(
        after.try_get::<i64>("", "indexes")?,
        indexes_before,
        "the migration builds no index on error_groups"
    );

    Migrator::down(&db, Some(1)).await?;
    assert!(!state()
        .await?
        .expect("state")
        .try_get::<bool>("", "settings")?);
    Migrator::up(&db, None).await?;
    Ok(())
}

/// A DNS provider that existed before `record_scope` keeps managing its
/// whole zones (NULL); a scope round-trips; down drops only the column.
#[tokio::test]
async fn test_dns_provider_record_scope_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping DNS record scope migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping DNS record scope migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261209_000011_dns_provider_record_scope";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared(
        "INSERT INTO dns_providers (id, name, provider_type, credentials, is_active, created_at, updated_at) \
         VALUES (7301, 'existing', 'cloudflare', 'encrypted', true, now(), now())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        provider_record_scope(&db, 7301).await?,
        None,
        "existing providers keep whole zones"
    );
    db.execute_unprepared(
        "UPDATE dns_providers SET record_scope = ARRAY['apps.example.com'] WHERE id = 7301",
    )
    .await?;
    assert_eq!(
        provider_record_scope(&db, 7301).await?,
        Some(vec!["apps.example.com".to_string()])
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns WHERE table_name = 'dns_providers' AND column_name = 'record_scope'".to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "down must remove record_scope");
    let survivors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM dns_providers WHERE id = 7301".to_string(),
        ))
        .await?;
    assert_eq!(survivors.len(), 1, "down must keep the provider");
    Ok(())
}

async fn provider_record_scope(
    db: &DatabaseConnection,
    id: i32,
) -> Result<Option<Vec<String>>, sea_orm::DbErr> {
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT record_scope FROM dns_providers WHERE id = {id}"),
        ))
        .await?
        .expect("the provider row");
    row.try_get::<Option<Vec<String>>>("", "record_scope")
}

/// The route-change sequence and the per-proxy-process table are added on an
/// existing database without touching anything else, numbering starts above
/// 0, and down removes both.
#[tokio::test]
async fn test_proxy_route_state_migration_up_and_down() -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping proxy route state migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping proxy route state migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261210_000002_proxy_route_state";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    let objects = || {
        db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('proxy_route_state') IS NOT NULL AS state, \
                    to_regclass('route_change_seq') IS NOT NULL AS seq"
                .to_string(),
        ))
    };
    let absent = objects().await?.expect("row");
    assert!(!absent.try_get::<bool>("", "state")?);
    assert!(!absent.try_get::<bool>("", "seq")?);

    Migrator::up(&db, Some(1)).await?;
    let present = objects().await?.expect("row");
    assert!(present.try_get::<bool>("", "state")?);
    assert!(present.try_get::<bool>("", "seq")?);
    let first = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT nextval('route_change_seq') AS change".to_string(),
        ))
        .await?
        .expect("row")
        .try_get::<i64>("", "change")?;
    assert_eq!(first, 1);
    db.execute_unprepared(
        "INSERT INTO proxy_route_state (process_id, hostname, pid) \
         VALUES ('00000000-0000-4000-8000-000000000001', 'proxy-host', 42)",
    )
    .await?;
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT applied_change, heartbeat_at IS NOT NULL AS beat FROM proxy_route_state"
                .to_string(),
        ))
        .await?
        .expect("row");
    assert_eq!(row.try_get::<i64>("", "applied_change")?, 0);
    assert!(row.try_get::<bool>("", "beat")?);

    roll_back_through(&db, name).await?;
    let removed = objects().await?.expect("row");
    assert!(!removed.try_get::<bool>("", "state")?);
    assert!(!removed.try_get::<bool>("", "seq")?);
    Migrator::up(&db, None).await?;
    Ok(())
}

const EMAIL_INBOUND_TABLES: [&str; 11] = [
    "email_inbound_domains",
    "email_inbound_addresses",
    "email_inbound_messages",
    "email_inbound_attachments",
    "email_inbound_unrouted",
    "email_inbound_probes",
    "email_inbound_rule_sets",
    "email_inbound_receipts",
    "email_inbound_handled",
    "email_inbound_missed",
    "email_inbound_recovery",
];

/// The webhook outbox `email.received` is stored in (a later migration,
/// rolled back with this one in the test below).
async fn existing_webhook_outbox_tables(db: &DatabaseConnection) -> anyhow::Result<Vec<String>> {
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT table_name::text AS name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name LIKE 'webhook\\_outbox%' \
             ORDER BY table_name"
                .to_string(),
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<_, _>>()?)
}

async fn existing_email_inbound_tables(db: &DatabaseConnection) -> anyhow::Result<Vec<String>> {
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT table_name::text AS name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name LIKE 'email\\_inbound\\_%' \
             ORDER BY table_name"
                .to_string(),
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get::<String>("", "name"))
        .collect::<Result<_, _>>()?)
}

#[tokio::test]
async fn test_email_inbound_migration_up_down_and_up_again() -> anyhow::Result<()> {
    if external_db_configured() {
        println!(
            "⏭️  Skipping test_email_inbound_migration_up_down_and_up_again: using external database via TEMPS_TEST_DATABASE_URL"
        );
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "⏭️  Skipping test_email_inbound_migration_up_down_and_up_again: Docker unavailable ({error})"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&db_url).await?;

    let target = "m20261215_000001_create_email_inbound";
    Migrator::up(&db, None).await?;
    let mut expected: Vec<String> = EMAIL_INBOUND_TABLES.iter().map(|t| t.to_string()).collect();
    expected.sort();
    assert_eq!(existing_email_inbound_tables(&db).await?, expected);
    let outbox = vec![
        "webhook_outbox".to_string(),
        "webhook_outbox_targets".to_string(),
    ];
    assert_eq!(existing_webhook_outbox_tables(&db).await?, outbox);

    // A message is stored once per (SES message, recipient), and an address
    // once per domain: ingest's idempotency depends on these.
    let indexes = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT indexdef FROM pg_indexes WHERE tablename LIKE 'email\\_inbound\\_%' \
             AND indexdef LIKE 'CREATE UNIQUE INDEX%'"
                .to_string(),
        ))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "indexdef"))
        .collect::<Result<Vec<_>, _>>()?;
    for needle in [
        "email_inbound_messages USING btree (ses_message_id, recipient)",
        "email_inbound_unrouted USING btree (ses_message_id, recipient)",
        "email_inbound_addresses USING btree (inbound_domain_id, local_part)",
        "email_inbound_rule_sets USING btree (account_id, region, name)",
        "email_inbound_receipts USING btree (sns_message_id)",
        "email_inbound_missed USING btree (inbound_domain_id, ses_message_id)",
    ] {
        assert!(
            indexes.iter().any(|index| index.contains(needle)),
            "no unique index on {needle}: {indexes:?}"
        );
    }

    // An event is delivered under one id, and owed once per webhook.
    let outbox_keys = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT indexdef FROM pg_indexes WHERE tablename LIKE 'webhook\\_outbox%' \
             AND indexdef LIKE 'CREATE UNIQUE INDEX%'"
                .to_string(),
        ))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "indexdef"))
        .collect::<Result<Vec<_>, _>>()?;
    for needle in [
        "webhook_outbox USING btree (event_id)",
        "webhook_outbox_targets USING btree (outbox_id, webhook_id)",
    ] {
        assert!(
            outbox_keys.iter().any(|index| index.contains(needle)),
            "no unique index on {needle}: {outbox_keys:?}"
        );
    }

    roll_back_through(&db, target).await?;
    assert!(existing_email_inbound_tables(&db).await?.is_empty());
    assert!(existing_webhook_outbox_tables(&db).await?.is_empty());
    Migrator::up(&db, None).await?;
    assert_eq!(existing_email_inbound_tables(&db).await?, expected);
    assert_eq!(existing_webhook_outbox_tables(&db).await?, outbox);

    // Domains that receive already when recovery arrives are swept from the
    // last mail they took in: older objects may belong to deleted messages.
    roll_back_through(&db, "m20261230_000003_email_inbound_recovery").await?;
    db.execute_unprepared(
        "INSERT INTO email_providers (id, name, provider_type, region, credentials) \
             VALUES (901, 'ses', 'ses', 'us-east-1', 'x'); \
         INSERT INTO email_domains (id, provider_id, domain, status) VALUES \
             (901, 901, 'busy.example.com', 'verified'), \
             (902, 901, 'quiet.example.com', 'verified'); \
         INSERT INTO email_inbound_domains \
             (id, provider_id, domain_id, domain, region, rule_name, last_received_at, created_at) \
             VALUES \
             (901, 901, 901, 'busy.example.com', 'us-east-1', 'r1', \
              '2025-07-07T10:00:00Z', '2025-07-01T10:00:00Z'), \
             (902, 901, 902, 'quiet.example.com', 'us-east-1', 'r2', \
              NULL, '2025-07-01T10:00:00Z');",
    )
    .await?;
    Migrator::up(&db, None).await?;
    let started = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_char(swept_through AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day \
             FROM email_inbound_recovery ORDER BY inbound_domain_id"
                .to_string(),
        ))
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "day"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(started, ["2025-07-07", "2025-07-01"]);

    // A message found and not taken in yet would not be found again.
    db.execute_unprepared(
        "INSERT INTO email_inbound_missed (inbound_domain_id, ses_message_id, s3_key, stored_at) \
         VALUES (901, 'm1', 'mail/m1', '2025-07-07T09:00:00Z')",
    )
    .await?;
    let refused = roll_back_through(&db, "m20261230_000003_email_inbound_recovery").await;
    assert!(
        matches!(&refused, Err(sea_orm::DbErr::Migration(reason)) if reason.contains("1 received")),
        "{refused:?}"
    );
    // One that was given up does not hold the rollback up.
    db.execute_unprepared("UPDATE email_inbound_missed SET failures = 5")
        .await?;
    roll_back_through(&db, "m20261230_000003_email_inbound_recovery").await?;
    Ok(())
}

/// #2410: `deployment_tokens.auto_injected` marks, per project and
/// environment, only the newest token the deploy pipeline minted (no
/// creator, no sandbox, not a workflow run's, a CI build's or a workspace
/// session's; renamed or not, and an environment's even when it was also
/// given an expiry or narrowed), so the pipeline stops reusing or replacing
/// anyone else's and older superseded tokens are not shown as injected. A
/// unique index then refuses a second injected token in a scope; `down`
/// drops both.
#[tokio::test]
async fn test_deployment_tokens_auto_injected_backfill_up_and_down() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261222_000001_deployment_tokens_auto_injected";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!(
                    "Skipping deployment token auto_injected migration test: Docker unavailable"
                );
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let before = Migrator::migrations().len() as u32 - steps_back_to(MIGRATION);
    Migrator::up(&db, Some(before)).await?;
    assert!(!column_exists(&db, "deployment_tokens", "auto_injected").await?);

    db.execute_unprepared(
        "INSERT INTO users (id,name,email,created_at,updated_at) VALUES \
         (9701,'Token owner','owner@example.com',now(),now());
         INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,\
         created_at,updated_at) VALUES (9701,'Inject test','repo','owner','/','main','nodejs',\
         'inject-test',now(),now()),(9702,'Inject other','repo','owner','/','main','nodejs',\
         'inject-other',now(),now()),(9703,'Inject renamed','repo','owner','/','main','nodejs',\
         'inject-renamed',now(),now()),(9704,'Inject narrowed','repo','owner','/','main','nodejs',\
         'inject-narrowed',now(),now());
         INSERT INTO environments (id,name,slug,subdomain,host,upstreams,created_at,updated_at,\
         project_id) VALUES (9704,'production','production','inject-narrowed-production','',\
         '[]',now(),now(),9704);
         INSERT INTO sandboxes (id,public_id,name,project_id,status) VALUES \
         (9701,'sbx_inject_one','one',9701,'running');
         INSERT INTO deployment_tokens (id,project_id,name,token_hash,token_prefix,permissions,\
         is_active,created_by,sandbox_id,expires_at,created_at,updated_at) VALUES \
         (9701,9701,'Auto-generated project token','h1','dt_a','[\"*\"]',true,NULL,NULL,NULL,now(),now()),\
         (9702,9702,'Auto-generated for environment 4 (2)','h2','dt_b','[\"*\"]',false,NULL,NULL,now(),now(),now()),\
         (9703,9701,'Auto-generated project token (3)','h3','dt_c','[\"*\"]',true,9701,NULL,NULL,now(),now()),\
         (9704,9701,'Auto-generated for environment 5','h4','dt_d','[\"*\"]',true,NULL,9701,NULL,now(),now()),\
         (9705,9701,'workflow-run-agent-1','h5','dt_e','[\"*\"]',true,NULL,NULL,now(),now(),now()),\
         (9706,9702,'Auto-generated for environment 4','h6','dt_f','[\"kv:read\"]',true,NULL,NULL,NULL,\
          now() - interval '1 day',now()),\
         (9707,9701,'Auto-generated project token (2)','h7','dt_g','[\"*\"]',true,NULL,NULL,NULL,\
          now() - interval '1 day',now()),\
         (9708,9703,'My app token','h8','dt_h','[\"events:write\"]',true,NULL,NULL,NULL,now(),now()),\
         (9710,9701,'ci-build-7','h10','tbr_','[\"build:execute\"]',true,NULL,NULL,\
          now() + interval '1 hour',now() + interval '1 minute',now()),\
         (9711,9701,'workspace-session-3','h11','dt_k','[\"*\"]',false,NULL,NULL,\
          now() - interval '1 hour',now() + interval '2 minute',now());
         INSERT INTO deployment_tokens (id,project_id,environment_id,name,token_hash,token_prefix,\
         permissions,is_active,created_by,sandbox_id,expires_at,created_at,updated_at) VALUES \
         (9712,9704,9704,'Production app','h12','dt_l','[\"emails:send\"]',true,NULL,NULL,\
          now() + interval '30 day',now() - interval '1 day',now()),\
         (9713,9704,9704,'Production app (mine)','h13','dt_m','[\"emails:send\"]',true,9701,\
          NULL,now() + interval '30 day',now(),now());",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM deployment_tokens WHERE auto_injected ORDER BY id",
        ))
        .await?;
    let marked = rows
        .iter()
        .map(|row| row.try_get::<i32>("", "id"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        marked,
        vec![9701, 9702, 9708, 9712],
        "only the newest of the pipeline's own tokens per scope is marked, whatever its \
         state or name, and an environment's whatever its name, expiry or permissions; the \
         ones it superseded, a user's (even a newer one of the same shape), a sandbox's, a \
         workflow run's and a newer CI build's or workspace session's are not"
    );
    // The narrowed one keeps its expiry and permissions: marking it is all
    // the backfill does.
    let narrowed = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT name, permissions::text AS permissions, expires_at > now() AS expires_later \
             FROM deployment_tokens WHERE id = 9712"
                .to_string(),
        ))
        .await?
        .expect("row");
    assert_eq!(narrowed.try_get::<String>("", "name")?, "Production app");
    assert_eq!(
        narrowed.try_get::<String>("", "permissions")?,
        "[\"emails:send\"]"
    );
    assert!(narrowed.try_get::<bool>("", "expires_later")?);
    let second = db
        .execute_unprepared(
            "INSERT INTO deployment_tokens (id,project_id,name,token_hash,token_prefix,permissions,\
             is_active,auto_injected,created_at,updated_at) VALUES \
             (9709,9701,'Second injected','h9','dt_i','[\"*\"]',true,true,now(),now())",
        )
        .await;
    assert!(
        second.is_err(),
        "a second injected token in a project's scope is refused"
    );

    roll_back_through(&db, MIGRATION).await?;
    assert!(!column_exists(&db, "deployment_tokens", "auto_injected").await?);
    let index = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT to_regclass('idx_deployment_tokens_one_injected_per_scope') IS NULL AS gone",
        ))
        .await?
        .expect("row");
    assert!(index.try_get::<bool>("", "gone")?);
    Migrator::up(&db, None).await?;
    assert!(column_exists(&db, "deployment_tokens", "auto_injected").await?);
    Ok(())
}

/// `vault_access_events` (ADR-132 §4) is a hypertable with 30-day retention,
/// keyed for idempotent writes, with no column for headers, bodies or query
/// strings, and `down` removes it.
///
/// It also runs after every migration already on `main` when it was added:
/// a database upgraded from there applies it last, so rolling back one step
/// reverts it and nothing else. Applying everything that sorts before it
/// must give that database's schema, `ai_usage_logs.write_id` included.
#[tokio::test]
async fn test_vault_access_events_migration_is_a_bounded_reversible_hypertable(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping vault access events migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping vault access events migration test: Docker unavailable: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261218_000002_vault_access_events";
    let query = |sql: &str| {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            sql.to_string(),
        ))
    };
    let columns = || {
        query(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'vault_access_events' ORDER BY column_name",
        )
    };

    let has_write_id = || async {
        query(
            "SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'ai_usage_logs' AND column_name = 'write_id'",
        )
        .await
        .map(|rows| !rows.is_empty())
    };

    Migrator::up(
        &db,
        Some(Migrator::migrations().len() as u32 - steps_back_to(target)),
    )
    .await?;
    assert!(columns().await?.is_empty());
    assert!(
        has_write_id().await?,
        "{target} must sort after the newest migration on main when it was added"
    );
    Migrator::up(&db, Some(1)).await?;

    let names = columns()
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "column_name"))
        .collect::<Result<Vec<_>, _>>()?;
    for forbidden in [
        "headers",
        "body",
        "query",
        "credential",
        "secret",
        "authorization",
    ] {
        assert!(
            names.iter().all(|name| !name.contains(forbidden)),
            "no column may hold {forbidden}: {names:?}"
        );
    }
    let hypertable = query(
        "SELECT 1 FROM timescaledb_information.hypertables \
         WHERE hypertable_name = 'vault_access_events'",
    )
    .await?;
    assert_eq!(hypertable.len(), 1, "a hypertable on `at`");
    let retention = query(
        "SELECT config::text AS config FROM timescaledb_information.jobs \
         WHERE proc_name = 'policy_retention' AND hypertable_name = 'vault_access_events'",
    )
    .await?;
    assert_eq!(retention.len(), 1, "a retention policy");
    assert!(retention[0]
        .try_get::<String>("", "config")?
        .contains("30 days"));
    let indexes = query("SELECT indexdef FROM pg_indexes WHERE tablename = 'vault_access_events'")
        .await?
        .iter()
        .map(|row| row.try_get::<String>("", "indexdef"))
        .collect::<Result<Vec<_>, _>>()?;
    for needle in ["(vault_id, at DESC)", "(consumer_id, at DESC)"] {
        assert!(
            indexes.iter().any(|index| index.contains(needle)),
            "no index on {needle}: {indexes:?}"
        );
    }

    // A retried event is stored once.
    for _ in 0..2 {
        db.execute_unprepared(
            "INSERT INTO vault_access_events (at, event_id, action, outcome) \
             VALUES ('2026-12-17T10:00:00Z', 'evt-1', 'proxy.inject', 'success') \
             ON CONFLICT (event_id, at) DO NOTHING",
        )
        .await?;
    }
    assert_eq!(query("SELECT 1 FROM vault_access_events").await?.len(), 1);

    // Rolling back one step from the upgraded database reverts this
    // migration only.
    Migrator::down(&db, Some(1)).await?;
    assert!(columns().await?.is_empty(), "down drops the table");
    assert!(has_write_id().await?, "and leaves the migration before it");
    Migrator::up(&db, None).await?;
    assert!(!columns().await?.is_empty());
    Ok(())
}

/// `log_chunks.merged_from` is added as a nullable column: a chunk stored
/// before it reads as no unfinished merge, a merged chunk can record its
/// sources, and `down` drops the column and keeps every chunk. `down` is
/// refused while a live merged chunk still records its sources, since the
/// column is the only record that they hold the same lines. Its partial
/// index is left to the post-migration build, which reads the whole table
/// concurrently; `down` drops it once built.
#[tokio::test]
async fn test_log_chunks_merged_from_is_added_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261218_000003_log_chunks_merged_from";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping log chunk merged_from migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    let insert = |id: &str, key: &str| {
        format!(
            "INSERT INTO log_chunks (id, project_id, env, service, container_id, started_at, \
             ended_at, storage_key, line_count, compressed_size_bytes, has_errors, line_offsets, \
             format_version) VALUES ('{id}', 1, 'prod', 'api', 'c1', now(), now(), '{key}', 1, \
             1, false, '{{}}', 2)"
        )
    };
    let before = "00000000-0000-0000-0000-000000000001";
    db.execute_unprepared(&insert(before, "before")).await?;

    Migrator::up(&db, None).await?;
    let merged = "00000000-0000-0000-0000-000000000002";
    db.execute_unprepared(&insert(merged, "merged")).await?;
    db.execute_unprepared(&format!(
        "UPDATE log_chunks SET merged_from = ARRAY['{before}']::uuid[] WHERE id = '{merged}'"
    ))
    .await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT storage_key, cardinality(merged_from) AS sources FROM log_chunks \
             ORDER BY storage_key"
                .to_string(),
        ))
        .await?;
    let rows: Vec<(String, Option<i32>)> = rows
        .iter()
        .map(|row| Ok((row.try_get("", "storage_key")?, row.try_get("", "sources")?)))
        .collect::<Result<_, sea_orm::DbErr>>()?;
    assert_eq!(
        rows,
        [
            ("before".to_string(), None),
            ("merged".to_string(), Some(1))
        ]
    );
    assert_eq!(
        unfinished_merges_index_count(&db).await?,
        0,
        "the migration does not scan log_chunks to build the index"
    );
    // As `run_post_migration_indexes` builds it after boot.
    db.execute_unprepared(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_log_chunks_unfinished_merges \
         ON log_chunks (container_id) WHERE deleted_at IS NULL AND merged_from IS NOT NULL",
    )
    .await?;
    assert_eq!(unfinished_merges_index_count(&db).await?, 1);

    let refused = roll_back_through(&db, MIGRATION).await;
    assert!(
        matches!(&refused, Err(error) if error.to_string().contains("unretired sources")),
        "a live unfinished swap refuses the rollback: {refused:?}"
    );
    assert_eq!(
        unfinished_merges_index_count(&db).await?,
        1,
        "a refused rollback drops nothing"
    );

    // The swap is settled: the merged chunk is withdrawn, which keeps its
    // recorded sources on a row that is no longer live.
    db.execute_unprepared(&format!(
        "UPDATE log_chunks SET deleted_at = now() WHERE id = '{merged}'"
    ))
    .await?;
    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(
        unfinished_merges_index_count(&db).await?,
        0,
        "the index is dropped"
    );
    let column = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM information_schema.columns \
             WHERE table_name = 'log_chunks' AND column_name = 'merged_from'"
                .to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(column.try_get::<i64>("", "n")?, 0, "the column is dropped");
    let chunks = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM log_chunks".to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(chunks.try_get::<i64>("", "n")?, 2, "every chunk is kept");
    Migrator::up(&db, None).await?;
    Ok(())
}

/// A rollback destroys nothing: recorded cutoffs survive it and the next
/// upgrade, a pending merge becomes an unfinished one of the previous release,
/// and one whose row reconciliation made loses only that row. A live chunk, a
/// finished merge and an already tombstoned one stay exactly as they were. An
/// empty table is dropped.
#[tokio::test]
async fn test_log_purge_cutoffs_is_added_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20270101_000001_log_purge_cutoffs";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping log purge cutoffs migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    let count = |sql: &'static str| {
        let db = &db;
        async move {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    sql.to_string(),
                ))
                .await?
                .expect("a count");
            row.try_get::<i64>("", "n")
        }
    };
    const TABLE: &str =
        "SELECT count(*) AS n FROM information_schema.tables WHERE table_name = 'log_purge_cutoffs'";
    const INDEXES: &str = "SELECT count(*) AS n FROM pg_indexes WHERE indexname IN \
         ('idx_log_chunks_merging', 'idx_log_chunks_unfinished_merges')";
    assert_eq!(count(TABLE).await?, 0);
    // As the previous release builds it after boot.
    db.execute_unprepared(
        "CREATE INDEX idx_log_chunks_unfinished_merges ON log_chunks (container_id) \
         WHERE deleted_at IS NULL AND merged_from IS NOT NULL",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert_eq!(count(TABLE).await?, 1);
    assert_eq!(count(INDEXES).await?, 0, "the old index is dropped");
    db.execute_unprepared(
        "CREATE INDEX idx_log_chunks_merging ON log_chunks (container_id) \
         WHERE merged_from IS NOT NULL",
    )
    .await?;
    db.execute_unprepared(
        "INSERT INTO log_purge_cutoffs (project_id, purged_before) VALUES (1, now())",
    )
    .await?;
    let id = |n: i32| format!("00000000-0000-0000-0000-00000000000{n}");
    let own_key = |n: i32| format!("logs/merged-{}.zst", id(n).replace('-', ""));
    const SOURCE: &str = "ARRAY[gen_random_uuid()]";
    for (n, key, deleted_at, merged_from) in [
        (1, "live".to_string(), "NULL", "NULL"),
        (2, own_key(2), "NULL", "NULL"),
        (3, own_key(3), "'2026-01-01T00:00:00Z'", SOURCE),
        (4, own_key(4), "'9999-01-01T00:00:00Z'", SOURCE),
        (
            5,
            "logs/merged-adopted.zst".to_string(),
            "'9999-01-01T00:00:00Z'",
            SOURCE,
        ),
    ] {
        db.execute_unprepared(&format!(
            "INSERT INTO log_chunks (id, project_id, env, service, container_id, started_at, \
             ended_at, storage_key, line_count, compressed_size_bytes, has_errors, line_offsets, \
             format_version, deleted_at, merged_from) VALUES \
             ('{}', 1, 'prod', 'api', 'c1', now(), now(), \
             '{key}', 1, 1, false, '{{}}', 2, {deleted_at}, {merged_from})",
            id(n)
        ))
        .await?;
    }
    let adopted_seq =
        count("SELECT seq AS n FROM log_chunks WHERE id = '00000000-0000-0000-0000-000000000005'")
            .await?;

    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(count(TABLE).await?, 1, "a recorded cutoff is kept");
    assert_eq!(count(INDEXES).await?, 0, "the new index is dropped");
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT right(id::text, 1) AS n, deleted_at IS NULL AS live, \
                    merged_from IS NOT NULL AS unfinished \
             FROM log_chunks ORDER BY id"
                .to_string(),
        ))
        .await?;
    let rows: Vec<(String, bool, bool)> = rows
        .iter()
        .map(|row| {
            Ok((
                row.try_get("", "n")?,
                row.try_get("", "live")?,
                row.try_get("", "unfinished")?,
            ))
        })
        .collect::<Result<_, sea_orm::DbErr>>()?;
    assert_eq!(
        rows,
        [
            ("1".to_string(), true, false),
            ("2".to_string(), true, false),
            ("3".to_string(), false, true),
            ("4".to_string(), true, true),
        ],
        "the pending merge is handed over and the adopted one's row is gone"
    );
    assert_eq!(
        count("SELECT chunk_seq AS n FROM log_line_forget_backlog").await?,
        adopted_seq,
        "the index forgets the row that is gone, and no other"
    );
    Migrator::up(&db, None).await?;
    assert_eq!(
        count("SELECT count(*) AS n FROM log_purge_cutoffs").await?,
        1,
        "the cutoff outlives a rollback and an upgrade"
    );
    db.execute_unprepared("DELETE FROM log_purge_cutoffs")
        .await?;
    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(count(TABLE).await?, 0, "an empty table is dropped");
    Migrator::up(&db, None).await?;
    assert_eq!(count(TABLE).await?, 1);
    Ok(())
}

/// How many indexes named `idx_log_chunks_unfinished_merges` exist.
async fn unfinished_merges_index_count(db: &DatabaseConnection) -> anyhow::Result<i64> {
    Ok(db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM pg_indexes \
             WHERE indexname = 'idx_log_chunks_unfinished_merges'"
                .to_string(),
        ))
        .await?
        .expect("a count")
        .try_get::<i64>("", "n")?)
}

/// `log_line_index_intents` is a new, empty table: an intent can be
/// recorded once it exists, `down` drops it and nothing else, and `up`
/// creates it again.
#[tokio::test]
async fn test_log_line_index_intents_is_created_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261218_000004_log_line_index_intents";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping log line index intents migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    db.execute_unprepared(
        "INSERT INTO log_line_index_intents (chunk_seq, deadline) VALUES (7, now()); \
         INSERT INTO log_line_forget_backlog (chunk_seq) VALUES (8)",
    )
    .await?;

    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(
        tables_named(&db, "log_line_index_intents").await?,
        0,
        "the table is dropped"
    );
    let backlog = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM log_line_forget_backlog".to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(
        backlog.try_get::<i64>("", "n")?,
        1,
        "forget requests are kept"
    );

    Migrator::up(&db, None).await?;
    assert_eq!(tables_named(&db, "log_line_index_intents").await?, 1);
    Ok(())
}

/// How many tables named `name` exist.
async fn tables_named(db: &DatabaseConnection, name: &str) -> anyhow::Result<i64> {
    Ok(db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM information_schema.tables WHERE table_name = $1",
            [name.into()],
        ))
        .await?
        .expect("a count")
        .try_get::<i64>("", "n")?)
}

/// A cron monitor's configured severity and the one a failure waits at are
/// columns, added nullable, so existing monitors keep NULL (a warning), and
/// `down` drops them and nothing else: a monitor given a severity keeps a
/// configuration the previous release can read.
#[tokio::test]
async fn test_cron_monitor_pending_alarm_severity_is_added_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261223_000004_cron_monitor_pending_alarm_severity";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!(
                    "Skipping cron monitor pending severity migration test: Docker unavailable"
                );
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let before = Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .unwrap_or_else(|| panic!("migration {MIGRATION} not found in Migrator"));
    Migrator::up(&db, Some(before as u32)).await?;
    assert_eq!(
        severity_columns(&db).await?,
        0,
        "absent before the migration"
    );
    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES ('cron-severity', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), \
                 'cron-severity'); \
         INSERT INTO cron_monitors (project_id, slug, config, status, next_expected_at, \
                 next_check_at, last_check_in_at) \
         SELECT id, 'nightly', 'null'::jsonb, 'unconfigured', now(), now(), now() \
         FROM projects WHERE slug = 'cron-severity'",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(severity_columns(&db).await?, 2);
    for column in ["alarm_severity", "pending_alarm_severity"] {
        assert!(column_is_nullable(&db, "cron_monitors", column).await?);
    }
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM cron_monitors WHERE slug = 'nightly' \
             AND alarm_severity IS NULL AND pending_alarm_severity IS NULL"
                .to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(kept.try_get::<i64>("", "n")?, 1, "no backfill");

    const CONFIG: &str = r#"{"schedule": {"type": "interval", "value": 5, "unit": "minute"}}"#;
    db.execute_unprepared(&format!(
        "UPDATE cron_monitors SET config = '{CONFIG}'::jsonb, managed_config = true, \
         alarm_severity = 'critical', pending_alarm_severity = 'critical'"
    ))
    .await?;

    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(severity_columns(&db).await?, 0, "down drops the columns");
    let monitors = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT count(*) AS n FROM cron_monitors WHERE config = '{CONFIG}'::jsonb"),
        ))
        .await?
        .expect("a count");
    assert_eq!(
        monitors.try_get::<i64>("", "n")?,
        1,
        "and keeps the monitor and its configuration"
    );
    Migrator::up(&db, None).await?;
    assert_eq!(severity_columns(&db).await?, 2);
    Ok(())
}

/// How many severity columns `cron_monitors` has.
async fn severity_columns(db: &DatabaseConnection) -> anyhow::Result<i64> {
    Ok(db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM information_schema.columns WHERE table_schema = 'public' \
             AND table_name = 'cron_monitors' \
             AND column_name IN ('alarm_severity', 'pending_alarm_severity')"
                .to_string(),
        ))
        .await?
        .expect("a count")
        .try_get::<i64>("", "n")?)
}

/// ADR-136: second-person approvals add four tables and a trigger on
/// `users`. Accounts that already have a second factor are backfilled with
/// the latest time it can have been enabled; the trigger keeps the record
/// for every later enable and disable; the settings table holds at most one
/// row; and down removes all of it without touching `users`.
#[tokio::test]
async fn second_person_approvals_migration_tracks_mfa_enrollment_and_round_trips(
) -> anyhow::Result<()> {
    use sea_orm::{DatabaseBackend, Statement};
    let container = start_pg_container!("second-person approvals");
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261225_000008_second_person_approvals";
    let migrations = Migrator::migrations();
    let migration = migrations.iter().find(|m| m.name() == target).unwrap();
    let manager = SchemaManager::new(&db);
    Migrator::up(&db, Some(migrations.len() as u32 - steps_back_to(target))).await?;

    // An enrolled account and one without a second factor, before the
    // migration exists.
    db.execute_unprepared(
        r#"
INSERT INTO users(id,name,email,mfa_enabled,updated_at)
    VALUES (9801,'Enrolled','enrolled@example.com',true,'2026-01-02T03:04:05Z'),
           (9802,'Not enrolled','plain@example.com',false,now());
"#,
    )
    .await?;
    migration.up(&manager).await?;

    let enrolled_at = |user_id: i32| {
        let db = &db;
        async move {
            db.query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT to_char(enrolled_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS') \
                     AS at FROM user_mfa_enrollments WHERE user_id = {user_id}"
                ),
            ))
            .await
            .map(|row| row.map(|row| row.try_get::<String>("", "at").unwrap()))
        }
    };
    assert_eq!(
        enrolled_at(9801).await?.as_deref(),
        Some("2026-01-02T03:04:05"),
        "an existing factor is dated by the account's last update"
    );
    assert_eq!(enrolled_at(9802).await?, None);

    // Enabling a factor records when; disabling it forgets it; re-enabling
    // starts the clock again.
    db.execute_unprepared("UPDATE users SET mfa_enabled = true WHERE id = 9802")
        .await?;
    let first = enrolled_at(9802).await?.expect("recorded on enable");
    db.execute_unprepared("UPDATE users SET mfa_enabled = false WHERE id = 9801")
        .await?;
    assert_eq!(enrolled_at(9801).await?, None, "forgotten on disable");
    db.execute_unprepared("UPDATE users SET mfa_enabled = true WHERE id = 9801")
        .await?;
    let renewed = enrolled_at(9801).await?.expect("recorded again");
    assert!(renewed.as_str() > "2026-01-02T03:04:05", "{renewed}");
    // An update that leaves the factor alone keeps the date.
    db.execute_unprepared("UPDATE users SET name = 'Renamed' WHERE id = 9802")
        .await?;
    assert_eq!(enrolled_at(9802).await?, Some(first));

    // A backup restore loads `users` with an empty `search_path`, as
    // `pg_dump` archives set it; the trigger must still find its table, or
    // the restore loses every account.
    db.execute_unprepared(
        r#"
BEGIN;
SET LOCAL search_path = '';
INSERT INTO public.users(id,name,email,mfa_enabled,updated_at)
    VALUES (9803,'Restored enrolled','restored-enrolled@example.com',true,now()),
           (9804,'Restored plain','restored-plain@example.com',false,now());
COMMIT;
"#,
    )
    .await?;
    assert!(
        enrolled_at(9803).await?.is_some(),
        "recorded during a restore"
    );
    assert_eq!(enrolled_at(9804).await?, None);

    // The one row is there from the start, so a write that depends on it can
    // lock it. Off by default, bounded values.
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT enabled, approver_mfa_min_age_hours, request_ttl_hours FROM approval_settings",
        ))
        .await?
        .expect("settings row");
    assert!(!row.try_get::<bool>("", "enabled")?);
    assert_eq!(row.try_get::<i32>("", "approver_mfa_min_age_hours")?, 24);
    assert_eq!(row.try_get::<i32>("", "request_ttl_hours")?, 24);
    assert!(db
        .execute_unprepared("INSERT INTO approval_settings (id) VALUES (2)")
        .await
        .is_err());
    assert!(db
        .execute_unprepared("UPDATE approval_settings SET request_ttl_hours = 0")
        .await
        .is_err());
    // A request held against a record keeps that record's fingerprint.
    db.execute_unprepared(
        "INSERT INTO approval_requests (action, requester_kind, required_permission, \
         requester_grant, summary, request_method, request_uri, request_digest, \
         request_body_encrypted, precondition, expires_at) VALUES ('change_project_source', \
         'api_key', 'projects:write', 'user', 's', 'PUT', '/api/projects/1', 'd', 'b', 'fingerprint', now())",
    )
    .await?;
    assert!(
        db.execute_unprepared(
            "INSERT INTO approval_requests (action, status, requester_kind, required_permission, \
             requester_grant, summary, request_method, request_uri, request_digest, \
             request_body_encrypted, expires_at) VALUES ('create_project', 'approved', \
             'api_key', 'projects:create', 'user', 's', 'POST', '/api/projects', 'd', 'b', now())"
        )
        .await
        .is_err(),
        "an unknown status is refused"
    );

    migration.down(&manager).await?;
    let left = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM information_schema.tables WHERE table_name IN \
             ('approval_settings','approval_requests','user_mfa_enrollments',\
              'user_password_recipients')",
        ))
        .await?
        .expect("count");
    assert_eq!(left.try_get::<i64>("", "n")?, 0);
    // `users` keeps working without the trigger.
    db.execute_unprepared("UPDATE users SET mfa_enabled = false WHERE id = 9801")
        .await?;
    migration.up(&manager).await?;
    Ok(())
}

/// `m20261224_000001_network_policy_settings`: an upgrade leaves every
/// environment as open as it was, the default applies only to environments
/// created after it is changed, and rolling back never widens a profile.
#[tokio::test]
async fn test_network_policy_settings_migration_keeps_existing_environments_open(
) -> anyhow::Result<()> {
    if external_db_configured() {
        println!("Skipping network policy settings migration test: external database configured");
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!(
                "Skipping network policy settings migration test: Docker unavailable: {error}"
            );
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let target = "m20261224_000001_network_policy_settings";
    let steps = steps_back_to(target);
    Migrator::up(&db, Some(Migrator::migrations().len() as u32 - steps)).await?;

    let id_of = |sql: String| {
        let db = &db;
        async move {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    sql,
                ))
                .await?
                .expect("a returned id");
            anyhow::Ok(row.try_get::<i32>("", "id")?)
        }
    };
    let project = id_of(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
             created_at, updated_at, slug, is_deleted, is_public_repo, attack_mode, \
             enable_preview_environments, source_type) \
         VALUES ('shop', 'r', 'o', '.', 'main', 'nextjs', NOW(), NOW(), 'shop', FALSE, TRUE, \
             FALSE, FALSE, 'git') RETURNING id"
            .to_string(),
    )
    .await?;
    let environment = |slug: &str| {
        format!(
            "INSERT INTO environments (name, slug, subdomain, host, upstreams, project_id, \
                 is_preview, created_at, updated_at) \
             VALUES ('{slug}', '{slug}', 'shop-{slug}', 'shop-{slug}', '[]'::json, {project}, \
                 FALSE, NOW(), NOW()) RETURNING id"
        )
    };
    let egress_of = |environment: i32| {
        let db = &db;
        async move {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    format!(
                        "SELECT egress FROM network_policy_profiles \
                         WHERE subject_kind = 'deployment' AND subject_id = {environment}"
                    ),
                ))
                .await?;
            anyhow::Ok(match row {
                Some(row) => Some(row.try_get::<Option<String>>("", "egress")?),
                None => None,
            })
        }
    };

    // An environment that predates the setting.
    let before = id_of(environment("before")).await?;
    assert_eq!(tables_named(&db, "network_policy_settings").await?, 0);

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(tables_named(&db, "network_policy_settings").await?, 1);
    let stored = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT default_environment_egress FROM network_policy_settings WHERE id = 0"
                .to_string(),
        ))
        .await?
        .expect("the settings row is created by the migration");
    assert_eq!(
        stored.try_get::<String>("", "default_environment_egress")?,
        "open",
        "an upgraded instance keeps today's default"
    );
    assert_eq!(
        egress_of(before).await?,
        None,
        "the migration writes no profile for an existing environment"
    );

    // Under the default nothing is written for a new environment either.
    let open = id_of(environment("open")).await?;
    assert_eq!(egress_of(open).await?, None);

    // Only `open` and `restricted` are instance defaults.
    assert!(db
        .execute_unprepared(
            "UPDATE network_policy_settings SET default_environment_egress = 'none' WHERE id = 0"
        )
        .await
        .is_err());
    // A second row cannot exist.
    assert!(db
        .execute_unprepared("INSERT INTO network_policy_settings (id) VALUES (1)")
        .await
        .is_err());

    db.execute_unprepared(
        "UPDATE network_policy_settings SET default_environment_egress = 'restricted' WHERE id = 0",
    )
    .await?;
    let restricted = id_of(environment("restricted")).await?;
    assert_eq!(
        egress_of(restricted).await?,
        Some(Some("restricted".to_string())),
        "a new environment starts with the instance default"
    );
    assert_eq!(
        egress_of(before).await?,
        None,
        "changing the default never changes an existing environment"
    );
    assert_eq!(egress_of(open).await?, None);

    // The revision a kind's rules and profiles last changed at follows them,
    // is one the shared revision has reached, and moves with nothing else.
    let kind_revision = |kind: &'static str| {
        let db = &db;
        async move {
            anyhow::Ok(
                match db
                    .query_one(sea_orm::Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Postgres,
                        "SELECT revision FROM network_policy_kind_revisions \
                         WHERE subject_kind = $1",
                        [kind.into()],
                    ))
                    .await?
                {
                    Some(row) => row.try_get::<i64>("", "revision")?,
                    None => 0,
                },
            )
        }
    };
    let after_profile = kind_revision("deployment").await?;
    assert!(after_profile > 0, "the restricted profile written above");
    assert!(after_profile <= network_policy_revision(&db).await?);
    assert_eq!(kind_revision("sandbox").await?, 0);
    db.execute_unprepared(
        "INSERT INTO nodes (name, token_hash, address, private_address) \
         VALUES ('worker-1', 'x', 'https://10.201.0.9:3100', '10.201.0.9')",
    )
    .await?;
    db.execute_unprepared("UPDATE network_policy_rules SET action = 'deny' WHERE subject_id = -1")
        .await?;
    assert_eq!(
        kind_revision("deployment").await?,
        after_profile,
        "neither a node nor a statement that touches no rule is a policy change"
    );
    db.execute_unprepared(&format!(
        "INSERT INTO network_policy_rules \
             (subject_kind, subject_id, direction, peer_kind, peer_ref, action, origin) \
         VALUES ('deployment', {restricted}, 'egress', 'cidr', '192.0.2.0/24', 'allow', \
             'operator')"
    ))
    .await?;
    let after_rule = kind_revision("deployment").await?;
    assert!(after_rule > after_profile, "a new rule");
    db.execute_unprepared("DELETE FROM network_policy_rules")
        .await?;
    let after_delete = kind_revision("deployment").await?;
    assert!(after_delete > after_rule, "a deleted rule");
    assert!(after_delete <= network_policy_revision(&db).await?);

    // A link also decides what may reach the service, so linking and
    // unlinking change the policy of both kinds.
    assert_eq!(
        kind_revision("service").await?,
        0,
        "an operator's rule belongs to its subject alone"
    );
    db.execute_unprepared(&format!(
        "INSERT INTO external_services (id, name, service_type, status, created_at, updated_at) \
             VALUES (8301, 'shop-db', 'postgres', 'running', now(), now()); \
         INSERT INTO project_services (project_id, service_id, created_at, updated_at) \
             VALUES ({project}, 8301, now(), now())"
    ))
    .await?;
    let linked = kind_revision("service").await?;
    assert!(linked > after_delete, "a link changes the service's policy");
    assert_eq!(kind_revision("deployment").await?, linked);
    db.execute_unprepared("DELETE FROM project_services WHERE service_id = 8301")
        .await?;
    let unlinked = kind_revision("service").await?;
    assert!(unlinked > linked, "so does removing it");
    assert_eq!(kind_revision("deployment").await?, unlinked);
    assert_eq!(kind_revision("sandbox").await?, 0);

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(tables_named(&db, "network_policy_settings").await?, 0);
    assert_eq!(tables_named(&db, "network_policy_kind_revisions").await?, 0);
    // Rules can still be written once the triggers are gone.
    db.execute_unprepared(&format!(
        "INSERT INTO network_policy_rules \
             (subject_kind, subject_id, direction, peer_kind, peer_ref, action, origin) \
         VALUES ('deployment', {restricted}, 'egress', 'cidr', '192.0.2.0/24', 'allow', \
             'operator')"
    ))
    .await?;
    assert_eq!(
        egress_of(restricted).await?,
        Some(Some("restricted".to_string())),
        "rolling back keeps the profile: it never widens what an environment reaches"
    );
    // Environments can still be created once the trigger is gone.
    let after_down = id_of(environment("after-down")).await?;
    assert_eq!(egress_of(after_down).await?, None);

    Migrator::up(&db, None).await?;
    assert_eq!(tables_named(&db, "network_policy_settings").await?, 1);
    Ok(())
}

/// A scan stored before the migration, or by the previous binary, has none of
/// the facts about its databases; all can be stored afterwards; `down` drops
/// them and keeps the scan and its counts.
#[tokio::test]
async fn test_vulnerability_scan_database_state_is_nullable_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261224_000021_vulnerability_scan_database_state";
    const COLUMNS: [&str; 4] = [
        "database_updated_at",
        "database_refresh_error",
        "stale_database",
        "java_database_updated_at",
    ];
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping scan database state migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;
    for column in COLUMNS {
        assert!(
            !column_exists(&db, "vulnerability_scans", column).await?,
            "{column} before up"
        );
    }
    const SCAN_COLUMNS: &str = "project_id, scanner_type, status, total_count, critical_count, \
        high_count, medium_count, low_count, unknown_count, started_at, created_at, updated_at";
    db.execute_unprepared(&format!(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, preset, created_at, updated_at) \
         VALUES (1, 'Sample site', 'sample-site', 'sample', 'example', '/', 'main', 'static', now(), now()); \
         INSERT INTO vulnerability_scans (id, {SCAN_COLUMNS}) \
         VALUES (7, 1, 'trivy', 'completed', 4, 1, 1, 1, 1, 0, now(), now(), now());"
    ))
    .await?;

    Migrator::up(&db, None).await?;
    let database_state = |id: i32| {
        let db = &db;
        async move {
            let row = db
                .query_one(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    format!(
                        "SELECT database_updated_at, database_refresh_error, stale_database, \
                                java_database_updated_at, total_count \
                         FROM vulnerability_scans WHERE id = {id}"
                    ),
                ))
                .await?
                .expect("the scan");
            anyhow::Ok((
                row.try_get::<Option<sea_orm::prelude::DateTimeUtc>>("", "database_updated_at")?,
                row.try_get::<Option<String>>("", "database_refresh_error")?,
                row.try_get::<Option<String>>("", "stale_database")?,
                row.try_get::<Option<sea_orm::prelude::DateTimeUtc>>(
                    "",
                    "java_database_updated_at",
                )?,
                row.try_get::<i32>("", "total_count")?,
            ))
        }
    };
    assert_eq!(
        database_state(7).await?,
        (None, None, None, None, 4),
        "an existing scan knows nothing about its databases"
    );
    // The previous binary names the columns it knows, and none of these.
    db.execute_unprepared(&format!(
        "INSERT INTO vulnerability_scans (id, {SCAN_COLUMNS}) \
         VALUES (9, 1, 'trivy', 'completed', 0, 0, 0, 0, 0, 0, now(), now(), now()); \
         UPDATE vulnerability_scans \
         SET database_updated_at = '2026-12-20T08:00:00Z', \
             database_refresh_error = 'failed to download Java DB: timeout', \
             stale_database = 'java', \
             java_database_updated_at = '2026-10-02T00:21:07Z' \
         WHERE id = 7"
    ))
    .await?;
    assert_eq!(database_state(9).await?, (None, None, None, None, 0));
    let (published, reason, stale, java_published, _) = database_state(7).await?;
    assert_eq!(
        published.map(|date| date.to_rfc3339()),
        Some("2026-12-20T08:00:00+00:00".to_string())
    );
    assert_eq!(
        reason.as_deref(),
        Some("failed to download Java DB: timeout")
    );
    assert_eq!(stale.as_deref(), Some("java"));
    assert_eq!(
        java_published.map(|date| date.to_rfc3339()),
        Some("2026-10-02T00:21:07+00:00".to_string())
    );

    roll_back_through(&db, MIGRATION).await?;
    for column in COLUMNS {
        assert!(
            !column_exists(&db, "vulnerability_scans", column).await?,
            "{column} dropped by down"
        );
    }
    // And up again, with the rows that exist by now: the scans and their
    // counts are kept, what was known about their database is not.
    Migrator::up(&db, None).await?;
    assert_eq!(database_state(7).await?, (None, None, None, None, 4));
    assert_eq!(database_state(9).await?, (None, None, None, None, 0));
    Ok(())
}

/// Existing connections get a scope from what they are: a GitHub App
/// installation or an ownerless connection is shared with the team, a token is
/// personal, also when nobody is recorded as its owner. A row inserted without
/// a scope (the previous binary after a rollback) is personal, and `down`
/// removes both columns.
#[tokio::test]
async fn test_git_connection_scope_backfills_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261225_000001_git_connection_scope";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping git connection scope migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    roll_back_through(&db, MIGRATION).await?;

    db.execute_unprepared(
        "INSERT INTO users (id, name, email, created_at, updated_at) \
         VALUES (8001, 'Owner', 'owner@example.com', now(), now()); \
         INSERT INTO users (id, name, email, created_at, updated_at) \
         VALUES (0, 'System', 'internal@example.com', now(), now()) ON CONFLICT DO NOTHING; \
         INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at) \
         VALUES (8001, 'Example', 'github', 'github_app', '{}', true, false, now(), now()); \
         INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, installation_id, is_active, created_at, updated_at) VALUES \
         (8001, 8001, 8001, 'app', 'Organization', '4242', true, now(), now()), \
         (8002, 8001, 8001, 'token', 'User', NULL, true, now(), now()), \
         (8003, 8001, NULL, 'ownerless', 'Organization', NULL, true, now(), now()), \
         (8004, 8001, 8001, 'blank-installation', 'User', '  ', true, now(), now()), \
         (8006, 8001, 0, 'internal-user', 'User', NULL, true, now(), now()); \
         INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, installation_id, access_token, refresh_token, is_active, created_at, updated_at) VALUES \
         (8007, 8001, 0, 'app-given-a-token', 'Organization', NULL, 'encrypted', NULL, true, now(), now()), \
         (8008, 8001, NULL, 'ownerless-grant', 'User', NULL, NULL, 'encrypted', true, now(), now()), \
         (8009, 8001, 0, 'app-with-a-cached-token', 'Organization', '4244', 'encrypted', NULL, true, now(), now())",
    )
    .await?;

    Migrator::up(&db, None).await?;
    assert_eq!(
        connection_scope(&db, 8001).await?,
        "team",
        "an App installation is shared"
    );
    assert_eq!(
        connection_scope(&db, 8002).await?,
        "personal",
        "a token stays personal"
    );
    assert_eq!(
        connection_scope(&db, 8003).await?,
        "team",
        "an ownerless connection is shared"
    );
    assert_eq!(
        connection_scope(&db, 8004).await?,
        "personal",
        "a blank installation is no App"
    );
    assert_eq!(
        connection_scope(&db, 8006).await?,
        "team",
        "the internal user is nobody, so its connection is ownerless"
    );
    assert_eq!(
        connection_scope(&db, 8007).await?,
        "personal",
        "someone's token entered on an App installation is not shared for them"
    );
    assert_eq!(
        connection_scope(&db, 8008).await?,
        "personal",
        "nor is a grant whose owner is not recorded"
    );
    assert_eq!(
        connection_scope(&db, 8009).await?,
        "team",
        "an App installation that caches its minted token is still shared"
    );

    db.execute_unprepared(
        "INSERT INTO git_provider_connections (id, provider_id, user_id, account_name, account_type, installation_id, is_active, created_at, updated_at) \
         VALUES (8005, 8001, 8001, 'old-binary', 'Organization', '4243', true, now(), now())",
    )
    .await?;
    assert_eq!(
        connection_scope(&db, 8005).await?,
        "personal",
        "a row without a scope is never shared by accident"
    );
    let invalid = db
        .execute_unprepared(
            "UPDATE git_provider_connections SET scope = 'everyone' WHERE id = 8001",
        )
        .await;
    assert!(invalid.is_err(), "only personal and team are accepted");

    roll_back_through(&db, MIGRATION).await?;
    let columns = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM information_schema.columns \
             WHERE table_name = 'git_provider_connections' AND column_name IN ('scope', 'team_id')"
                .to_string(),
        ))
        .await?
        .expect("a count")
        .try_get::<i64>("", "n")?;
    assert_eq!(columns, 0, "down removes scope and team_id");
    Ok(())
}

/// The stored scope of git connection `id`.
async fn connection_scope(db: &DatabaseConnection, id: i32) -> anyhow::Result<String> {
    Ok(db
        .query_one(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT scope FROM git_provider_connections WHERE id = $1",
            [id.into()],
        ))
        .await?
        .expect("the connection exists")
        .try_get::<String>("", "scope")?)
}

/// An upgrade leaves deployments as they were; the migration can run again
/// over its own result, and reverses.
#[tokio::test]
async fn test_resolved_image_is_added_and_reversed() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261225_000005_deployment_resolved_image";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping resolved image migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let before = Migrator::migrations().len() as u32 - steps_back_to(MIGRATION);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared(
        "INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, preset, \
         created_at, updated_at, slug) \
         VALUES (1, 'shop', '', '', '.', 'main', 'dockerfile', now(), now(), 'shop'); \
         INSERT INTO environments (id, project_id, name, slug, host, upstreams, subdomain, \
         created_at, updated_at) \
         VALUES (1, 1, 'Production', 'production', 'shop', '[]', 'shop', now(), now()); \
         INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
         image_name, created_at, updated_at) \
         VALUES (1, 1, 1, 'shop-1', 'deployed', '{}', 'nginx:1', now(), now())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;

    let count = |sql: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                sql.to_string(),
            ))
            .await?
            .expect("a count")
            .try_get::<i64>("", "n")
        }
    };
    assert_eq!(
        count(
            "SELECT count(*) AS n FROM deployments \
             WHERE image_name = 'nginx:1' AND resolved_image IS NULL"
        )
        .await?,
        1,
        "an earlier deployment is unchanged"
    );

    let pinned = "SELECT count(*) AS n FROM deployments WHERE resolved_image = 'nginx@sha256:1'";
    db.execute_unprepared("UPDATE deployments SET resolved_image = 'nginx@sha256:1'")
        .await?;
    db.execute_unprepared(&format!(
        "DELETE FROM seaql_migrations WHERE version = '{MIGRATION}'"
    ))
    .await?;
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(count(pinned).await?, 1, "running again keeps the digests");

    roll_back_through(&db, MIGRATION).await?;
    assert!(count(pinned).await.is_err(), "the column is gone");
    Migrator::up(&db, None).await?;
    assert_eq!(count(pinned).await?, 0);
    Ok(())
}

/// `environment_image_sources` is a new table (ADR-140): an environment can
/// follow one image, the checks refuse a policy or an interval the scanner
/// could not honour, the source goes with its environment, `down` drops the
/// table and nothing else, and `up` creates it again.
#[tokio::test]
async fn test_environment_image_sources_is_created_checked_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261225_000003_create_environment_image_sources";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping environment image sources migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    Migrator::up(&db, None).await?;
    assert!(
        column_is_nullable(&db, "environment_image_sources", "registry_wait_until").await?,
        "a source no registry told to wait has none"
    );

    db.execute_unprepared(
        "INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,\
         created_at,updated_at) VALUES \
         (9801,'Follows','repo','owner','/','main','nodejs','image-source-test',now(),now()); \
         INSERT INTO environments (id,name,slug,subdomain,host,upstreams,created_at,updated_at,\
         project_id) VALUES \
         (9811,'production','production','image-source-production','','[]',now(),now(),9801), \
         (9812,'staging','staging','image-source-staging','','[]',now(),now(),9801); \
         INSERT INTO environment_image_sources (project_id, environment_id, registry_host, \
         repository, policy, tag) VALUES (9801, 9811, 'ghcr.io', 'org/app', 'tag', 'latest');",
    )
    .await?;

    // What a row gets when the caller names only what it follows.
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT interval_seconds, paused, generation, consecutive_failures, claim_seq, \
             (last_attempt_seq IS NULL AND last_attempt_settled_at IS NULL \
              AND last_attempt_resent_at IS NULL) AS no_attempt, \
             next_scan_at <= now() AS due FROM environment_image_sources \
             WHERE environment_id = 9811"
                .to_string(),
        ))
        .await?
        .expect("the source");
    assert_eq!(row.try_get::<i32>("", "interval_seconds")?, 300);
    assert!(!row.try_get::<bool>("", "paused")?);
    assert_eq!(row.try_get::<i32>("", "generation")?, 0);
    assert_eq!(row.try_get::<i32>("", "consecutive_failures")?, 0);
    assert_eq!(
        row.try_get::<i64>("", "claim_seq")?,
        0,
        "no scan has claimed it yet"
    );
    assert!(
        row.try_get::<bool>("", "no_attempt")?,
        "and nothing was attempted for it"
    );
    assert!(
        row.try_get::<bool>("", "due")?,
        "a new source is scanned at the next tick, not an interval later"
    );

    for (what, statement) in [
        (
            "a second source for the same environment",
            "INSERT INTO environment_image_sources (project_id, environment_id, registry_host, \
             repository, policy, tag) VALUES (9801, 9811, 'ghcr.io', 'org/other', 'tag', 'v1')",
        ),
        (
            "a policy the scanner does not know",
            "INSERT INTO environment_image_sources (project_id, environment_id, registry_host, \
             repository, policy) VALUES (9801, 9812, 'ghcr.io', 'org/app', 'newest')",
        ),
        (
            "an interval under a minute",
            "INSERT INTO environment_image_sources (project_id, environment_id, registry_host, \
             repository, policy, tag, interval_seconds) \
             VALUES (9801, 9812, 'ghcr.io', 'org/app', 'tag', 'latest', 5)",
        ),
        (
            "an interval over a day",
            "INSERT INTO environment_image_sources (project_id, environment_id, registry_host, \
             repository, policy, tag, interval_seconds) \
             VALUES (9801, 9812, 'ghcr.io', 'org/app', 'tag', 'latest', 86401)",
        ),
    ] {
        assert!(
            db.execute_unprepared(statement).await.is_err(),
            "{what} must be refused"
        );
    }

    // Why it is paused is a later column without a default or a backfill:
    // taking it away and adding it again leaves a paused source paused, for
    // no stated reason, which reads as "a person did".
    const PAUSE_REASON: &str = "m20261228_000001_image_source_pause_reason";
    db.execute_unprepared(
        "UPDATE environment_image_sources SET paused = true, pause_reason = 'rollback' \
         WHERE environment_id = 9811",
    )
    .await?;
    roll_back_through(&db, PAUSE_REASON).await?;
    assert!(!column_exists(&db, "environment_image_sources", "pause_reason").await?);
    Migrator::up(&db, None).await?;
    assert!(column_is_nullable(&db, "environment_image_sources", "pause_reason").await?);
    let row = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT paused, pause_reason FROM environment_image_sources \
             WHERE environment_id = 9811"
                .to_string(),
        ))
        .await?
        .expect("the source");
    assert!(row.try_get::<bool>("", "paused")?);
    assert_eq!(row.try_get::<Option<String>>("", "pause_reason")?, None);

    // The source belongs to its environment and goes with it.
    db.execute_unprepared("DELETE FROM environments WHERE id = 9811")
        .await?;
    let remaining = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM environment_image_sources".to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(remaining.try_get::<i64>("", "n")?, 0);

    roll_back_through(&db, MIGRATION).await?;
    assert_eq!(
        tables_named(&db, "environment_image_sources").await?,
        0,
        "the table is dropped"
    );
    let environments = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(*) AS n FROM environments WHERE project_id = 9801".to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(
        environments.try_get::<i64>("", "n")?,
        1,
        "environments are untouched"
    );

    Migrator::up(&db, None).await?;
    assert_eq!(tables_named(&db, "environment_image_sources").await?, 1);
    Ok(())
}

/// `rotated_at` is added to API keys and project tokens as a nullable column
/// with no backfill: an existing credential reads as never rotated and counts
/// as unused from its creation. `down` drops the column and nothing else.
#[tokio::test]
async fn test_credential_rotated_at_is_added_without_backfill_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261225_000007_credential_rotated_at";
    const TABLES: [&str; 2] = ["api_keys", "deployment_tokens"];
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping credential rotated_at migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    credential_rotated_at_round_trip(&db, MIGRATION, TABLES).await
}

async fn credential_rotated_at_round_trip(
    db: &DatabaseConnection,
    migration: &str,
    tables: [&'static str; 2],
) -> anyhow::Result<()> {
    let before = Migrator::migrations()
        .iter()
        .position(|candidate| candidate.name() == migration)
        .unwrap_or_else(|| panic!("migration {migration} not found in Migrator"));
    Migrator::up(db, Some(before as u32)).await?;
    for table in tables {
        assert!(
            !column_exists(db, table, "rotated_at").await?,
            "{table}.rotated_at is absent before the migration"
        );
    }
    db.execute_unprepared(
        "INSERT INTO users (name, email, email_verified, mfa_enabled, created_at, updated_at) \
         VALUES ('Sample', 'sample@example.com', true, false, now(), now()); \
         INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
                 created_at, updated_at, slug) \
         VALUES ('rotation', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'rotation'); \
         INSERT INTO api_keys (name, key_hash, key_prefix, user_id, role_type, is_active, \
                 created_at, updated_at) \
         SELECT 'existing', 'hash-existing', 'tk_examp', id, 'reader', true, now(), now() \
         FROM users WHERE email = 'sample@example.com'; \
         INSERT INTO deployment_tokens (project_id, name, token_hash, token_prefix, is_active, \
                 created_at, updated_at) \
         SELECT id, 'existing', 'hash-existing', 'dt_examp', true, now(), now() \
         FROM projects WHERE slug = 'rotation'",
    )
    .await?;
    let existing = |table: &'static str, condition: &'static str| async move {
        anyhow::Ok(
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT count(*) AS n FROM {table} WHERE name = 'existing' {condition}"),
            ))
            .await?
            .expect("a count")
            .try_get::<i64>("", "n")?,
        )
    };

    Migrator::up(db, Some(1)).await?;
    for table in tables {
        assert!(column_is_nullable(db, table, "rotated_at").await?);
        assert_eq!(
            existing(table, "AND rotated_at IS NULL").await?,
            1,
            "{table}: no backfill, an existing credential was never rotated"
        );
    }
    db.execute_unprepared(
        "UPDATE api_keys SET rotated_at = now(); UPDATE deployment_tokens SET rotated_at = now()",
    )
    .await?;

    roll_back_through(db, migration).await?;
    for table in tables {
        assert!(
            !column_exists(db, table, "rotated_at").await?,
            "down drops {table}.rotated_at"
        );
        assert_eq!(existing(table, "").await?, 1, "{table}: the row is kept");
    }
    Migrator::up(db, None).await?;
    for table in tables {
        assert!(column_exists(db, table, "rotated_at").await?);
    }
    Ok(())
}

/// Storing a variable's value in another encrypted form, marked as such by its
/// transaction, is not a change of the value: no history entry, detection
/// marker and check results kept. Anything else keeps the triggers as they
/// were, also inside a marked transaction, and `down` restores the functions.
#[tokio::test]
async fn test_env_var_reencryption_is_not_a_value_change_and_reverses() -> anyhow::Result<()> {
    const MIGRATION: &str = "m20261225_000032_env_var_reencryption_triggers";
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            println!("Docker is not available, skipping test: {error}");
            return Ok(());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    env_var_reencryption_round_trip(&db, MIGRATION).await
}

async fn env_var_reencryption_round_trip(
    db: &DatabaseConnection,
    migration: &str,
) -> anyhow::Result<()> {
    const MARK: &str = "SELECT set_config('temps.env_var_reencryption', 'on', true);";
    // Their code, whatever its indentation.
    let functions = || async move {
        anyhow::Ok(
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT string_agg(regexp_replace(prosrc, '\\s+', ' ', 'g'), '|' ORDER BY proname) \
                        AS sources FROM pg_proc \
                 WHERE proname IN ('record_env_var_history', \
                                   'reschedule_http_checks_after_env_change')",
            ))
            .await?
            .expect("both functions")
            .try_get::<String>("", "sources")?,
        )
    };
    // Runs `update` in its own transaction against a variable with a finished
    // check, and reports whether it entered the history, whether the check
    // became due, and whether detection forgot the variable.
    let effect = |update: String| async move {
        db.execute_unprepared(
            "DELETE FROM env_var_history; \
             UPDATE http_checks SET next_check_at = NOW() + INTERVAL '1 day', last_result = '{}'; \
             DELETE FROM env_var_history; \
             INSERT INTO env_check_detection(env_var_id, observed_updated_at) \
             SELECT id, NOW() FROM env_vars ON CONFLICT DO NOTHING",
        )
        .await?;
        db.execute_unprepared(&format!("BEGIN; {update}; COMMIT"))
            .await?;
        let row = db
            .query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT EXISTS(SELECT 1 FROM env_var_history) AS recorded, \
                        EXISTS(SELECT 1 FROM http_checks WHERE next_check_at <= NOW()) AS due, \
                        NOT EXISTS(SELECT 1 FROM env_check_detection) AS forgotten",
            ))
            .await?
            .expect("one row");
        anyhow::Ok((
            row.try_get::<bool>("", "recorded")?,
            row.try_get::<bool>("", "due")?,
            row.try_get::<bool>("", "forgotten")?,
        ))
    };
    let edited = (true, true, true);
    let untouched = (false, false, false);

    let before = Migrator::migrations()
        .iter()
        .position(|candidate| candidate.name() == migration)
        .unwrap_or_else(|| panic!("migration {migration} not found in Migrator"));
    Migrator::up(db, Some(before as u32)).await?;
    let original = functions().await?;
    db.execute_unprepared(
        "INSERT INTO projects (name, repo_name, repo_owner, directory, main_branch, preset, \
                 created_at, updated_at, slug) \
         VALUES ('shop', 'repo', 'owner', '.', 'main', 'nodejs', now(), now(), 'shop'); \
         INSERT INTO env_vars (project_id, key, value, created_at, updated_at) \
         SELECT id, 'TOKEN', 'plain', now(), now() FROM projects; \
         INSERT INTO http_checks (project_id, env_var_id, name, encrypted_spec) \
         SELECT project_id, id, 'check', 'spec' FROM env_vars",
    )
    .await?;
    assert_eq!(
        effect(format!(
            "{MARK} UPDATE env_vars SET value = 'sealed-1', is_encrypted = TRUE"
        ))
        .await?,
        edited,
        "the mark means nothing before the migration"
    );

    Migrator::up(db, Some(1)).await?;
    db.execute_unprepared("UPDATE env_vars SET value = 'plain', is_encrypted = FALSE")
        .await?;
    assert_eq!(
        effect(format!(
            "{MARK} UPDATE env_vars SET value = 'sealed-2', is_encrypted = TRUE"
        ))
        .await?,
        untouched
    );
    assert_eq!(
        effect("UPDATE env_vars SET value = 'sealed-3'".to_string()).await?,
        edited,
        "the mark ended with its transaction"
    );
    assert_eq!(
        effect(format!(
            "{MARK} UPDATE env_vars SET value = 'sealed-4', updated_at = now()"
        ))
        .await?,
        edited,
        "an edit sets updated_at and counts even when marked"
    );

    roll_back_through(db, migration).await?;
    assert_eq!(functions().await?, original, "down restores both functions");
    assert_eq!(
        effect(format!("{MARK} UPDATE env_vars SET value = 'sealed-5'")).await?,
        edited
    );
    Migrator::up(db, None).await?;
    assert_ne!(functions().await?, original);
    Ok(())
}

/// The upgrade marks no provider for account emails, not even an enabled
/// `email` one that already existed: who added it is unknown, so an
/// administrator chooses. New rows default to unmarked, and `down` removes
/// the column and keeps the rows.
#[tokio::test]
async fn test_account_email_flag_starts_unset_for_every_provider() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping account email migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261226_000001_notification_provider_account_email";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared(
        "INSERT INTO notification_providers (id, name, provider_type, config, enabled, \
         created_at, updated_at) VALUES \
         (9101, 'enabled email', 'email', 'x', true, now(), now()), \
         (9102, 'disabled email', 'email', 'x', false, now(), now()), \
         (9103, 'slack', 'slack', 'x', true, now(), now())",
    )
    .await?;

    Migrator::up(&db, Some(1)).await?;
    let flags = |id: i32| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT use_for_account_email FROM notification_providers WHERE id = {id}"),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("notification provider {id} is missing"))?
            .try_get::<bool>("", "use_for_account_email")
            .map_err(anyhow::Error::from)
        }
    };
    assert!(
        !flags(9101).await?,
        "an existing enabled email provider is not trusted for account emails"
    );
    assert!(
        !flags(9102).await?,
        "a disabled email provider is not marked"
    );
    assert!(!flags(9103).await?, "a non-email provider is never marked");
    db.execute_unprepared(
        "INSERT INTO notification_providers (id, name, provider_type, config, enabled, \
         created_at, updated_at) VALUES (9104, 'new email', 'email', 'x', true, now(), now())",
    )
    .await?;
    assert!(
        !flags(9104).await?,
        "a provider added after the upgrade starts unmarked"
    );

    Migrator::down(&db, Some(1)).await?;
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'notification_providers' \
             AND column_name = 'use_for_account_email'"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "down must remove use_for_account_email");
    let survivors = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM notification_providers WHERE id BETWEEN 9101 AND 9104".to_string(),
        ))
        .await?;
    assert_eq!(survivors.len(), 4, "down must keep the providers");
    Ok(())
}

/// A port is recorded once, and only a new one makes the proxies reload their
/// routes. The rows go with their sandbox, and `down` removes the table.
#[tokio::test]
async fn test_sandbox_preview_hosts_announce_only_new_ports() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping sandbox preview host migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&url).await?;
    let name = "m20261229_000001_create_sandbox_preview_hosts";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    db.execute_unprepared(
        "INSERT INTO sandboxes (id, public_id, name) VALUES (9101, 'sbx_00000000000000aa', 'a')",
    )
    .await?;
    Migrator::up(&db, Some(1)).await?;

    let mut listener = sqlx::postgres::PgListener::connect(&url).await?;
    listener.listen("route_table_changes").await?;
    let ask = "INSERT INTO sandbox_preview_hosts (sandbox_id, port) VALUES (9101, 3000) \
               ON CONFLICT (sandbox_id, port) DO NOTHING";
    for announced in [true, false] {
        db.execute_unprepared(ask).await?;
        let wait = std::time::Duration::from_millis(if announced { 5000 } else { 300 });
        let heard = tokio::time::timeout(wait, listener.recv()).await.is_ok();
        assert_eq!(heard, announced);
    }
    for bad in [0, 65536] {
        assert!(
            db.execute_unprepared(&format!(
                "INSERT INTO sandbox_preview_hosts (sandbox_id, port) VALUES (9101, {bad})"
            ))
            .await
            .is_err(),
            "port {bad} must be refused"
        );
    }

    // Destroying it announces a reload, for a sandbox with a recorded port only.
    db.execute_unprepared(
        "INSERT INTO sandboxes (id, public_id, name) VALUES (9102, 'sbx_00000000000000bb', 'b')",
    )
    .await?;
    for (sandbox, announced) in [(9102, false), (9101, true)] {
        db.execute_unprepared(&format!(
            "UPDATE sandboxes SET status = 'destroyed' WHERE id = {sandbox}"
        ))
        .await?;
        let wait = std::time::Duration::from_millis(if announced { 5000 } else { 300 });
        let heard = tokio::time::timeout(wait, listener.recv()).await.is_ok();
        assert_eq!(heard, announced, "sandbox {sandbox}");
    }

    db.execute_unprepared("DELETE FROM sandboxes WHERE id = 9101")
        .await?;
    let count = |sql: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                sql.to_string(),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("no count row"))?
            .try_get::<i64>("", "n")
            .map_err(anyhow::Error::from)
        }
    };
    assert_eq!(
        count("SELECT count(*) AS n FROM sandbox_preview_hosts").await?,
        0
    );

    Migrator::down(&db, Some(1)).await?;
    assert_eq!(
        count(
            "SELECT count(*) AS n FROM information_schema.tables \
             WHERE table_name = 'sandbox_preview_hosts'"
        )
        .await?,
        0
    );
    Ok(())
}

/// A service keeps the members it was asked for while it has none. No service
/// that is there gets any, and `down` removes the column and no service.
#[tokio::test]
async fn test_requested_members_are_kept_on_the_service_and_reverse() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping requested members migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    requested_members_round_trip(&db).await
}

/// The round trip of [`test_requested_members_are_kept_on_the_service_and_reverse`]
/// on an empty database.
async fn requested_members_round_trip(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    let name = "m20261230_000001_add_external_services_requested_members";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(db, Some(before)).await?;
    let insert = |id: i32| {
        format!(
            "INSERT INTO external_services (id, name, service_type, status, topology, created_at, \
             updated_at) VALUES ({id}, 'orders-{id}', 'postgres', 'failed', 'cluster', now(), now())"
        )
    };
    db.execute_unprepared(&insert(9101)).await?;

    Migrator::up(db, Some(1)).await?;
    db.execute_unprepared(&insert(9102)).await?;
    db.execute_unprepared(
        "UPDATE external_services SET requested_members = \
         '[{\"role\": \"monitor\", \"node_id\": 3}]'::jsonb WHERE id = 9102",
    )
    .await?;
    let rows = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT requested_members -> 0 ->> 'node_id' AS node FROM external_services \
             WHERE id > 9100 ORDER BY id"
                .to_string(),
        ))
        .await?;
    let kept = rows
        .iter()
        .map(|row| row.try_get::<Option<String>>("", "node"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(kept, [None, Some("3".to_string())]);

    // The request is the only record of that cluster's members.
    let refused = roll_back_through(db, name)
        .await
        .expect_err("down must not lose a request");
    assert!(refused.to_string().contains("9102"), "{refused}");
    let kept = db
        .query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT count(requested_members)::int AS requests FROM external_services".to_string(),
        ))
        .await?
        .expect("a count");
    assert_eq!(kept.try_get::<i32>("", "requests")?, 1);

    // Once it has member rows, they say it.
    db.execute_unprepared(
        "INSERT INTO service_members (service_id, role, container_name, status, ordinal, \
         created_at, updated_at) \
         VALUES (9102, 'monitor', 'postgres-orders-9102-monitor', 'failed', 0, now(), now())",
    )
    .await?;
    let earlier = Migrator::get_applied_migrations(db).await?.len() - 1;
    roll_back_through(db, name).await?;
    assert_eq!(
        Migrator::get_applied_migrations(db).await?.len(),
        earlier,
        "only this migration is undone"
    );
    let columns = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'external_services' AND column_name = 'requested_members'"
                .to_string(),
        ))
        .await?;
    assert!(columns.is_empty(), "down must remove requested_members");
    let services = db
        .query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM external_services WHERE id > 9100".to_string(),
        ))
        .await?;
    assert_eq!(services.len(), 2, "down must keep the services");
    Ok(())
}

/// The files of a captured email go with it, a file is recorded once, and
/// `down` leaves the emails themselves alone.
#[tokio::test]
async fn test_email_replies_and_attachments_are_additive() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping email attachment migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    let db = connect_with_retries(&url).await?;
    let before =
        Migrator::migrations().len() as u32 - steps_back_to("m20261230_000001_email_reply_headers");
    Migrator::up(&db, Some(before)).await?;
    let first = "00000000-0000-4000-8000-000000000001";
    let second = "00000000-0000-4000-8000-000000000002";
    for id in [first, second] {
        db.execute_unprepared(&format!(
            "INSERT INTO emails (id, from_address, to_addresses, subject, status) \
             VALUES ('{id}', 'a@example.com', '[\"b@example.net\"]', 's', 'captured')"
        ))
        .await?;
    }
    Migrator::up(&db, Some(2)).await?;

    let count = |sql: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                sql.to_string(),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("no count row"))?
            .try_get::<i64>("", "n")
            .map_err(anyhow::Error::from)
        }
    };
    assert_eq!(
        count(
            "SELECT count(*) AS n FROM emails \
             WHERE in_reply_to IS NULL AND reference_ids IS NULL AND attachments IS NULL"
        )
        .await?,
        2,
        "emails sent before the upgrade answer nothing and have no files"
    );
    for id in [first, second] {
        let add = format!(
            "INSERT INTO email_attachment_contents (email_id, position, content) \
             VALUES ('{id}', 0, 'x')"
        );
        db.execute_unprepared(&add).await?;
        assert!(db.execute_unprepared(&add).await.is_err(), "recorded twice");
    }
    db.execute_unprepared(&format!("DELETE FROM emails WHERE id = '{first}'"))
        .await?;
    assert_eq!(
        count("SELECT count(*) AS n FROM email_attachment_contents").await?,
        1,
        "only the files of the deleted email go"
    );

    roll_back_through(&db, "m20261230_000001_email_reply_headers").await?;
    assert_eq!(count("SELECT count(*) AS n FROM emails").await?, 1);
    assert_eq!(
        count(
            "SELECT count(*) AS n FROM information_schema.columns \
             WHERE table_name = 'email_attachment_contents' \
                OR (table_name = 'emails' \
                    AND column_name IN ('in_reply_to', 'reference_ids', 'attachments'))"
        )
        .await?,
        0
    );
    Ok(())
}

/// The upgrade keeps every sender domain as it is, a verified one included,
/// and confirms none. One step back from there removes this change and nothing
/// that was released before it, and upgrading again starts unconfirmed. While
/// it is in place, a confirmation goes when its domain stops being verified.
#[tokio::test]
async fn test_email_domain_trust_starts_unconfirmed_and_changes_no_status() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping email domain trust migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261230_000011_email_domain_trust_confirmed_at";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    // Everything released before this migration sorts before it, so that one
    // step back takes away this change and nothing else.
    for (table, column) in [
        ("environment_image_sources", "pause_reason"),
        ("reachability_transitions", "extent"),
    ] {
        assert!(
            column_exists(&db, table, column).await?,
            "{table}.{column} must exist before {name} runs"
        );
    }
    for statement in [
        "INSERT INTO email_providers (id, name, provider_type, region, credentials, created_at, updated_at) \
         VALUES (9201, 'relay', 'smtp', '', 'x', now(), now()), \
                (9202, 'ses', 'ses', 'us-east-1', 'x', now(), now())",
        "INSERT INTO email_domains (id, provider_id, domain, status, last_verified_at, created_at, updated_at) \
         VALUES (9301, 9201, 'relay.example.test', 'verified', now(), now(), now()), \
                (9302, 9201, 'waiting.example.test', 'pending', NULL, now(), now()), \
                (9303, 9202, 'ses.example.test', 'verified', now(), now(), now())",
        "INSERT INTO projects (id, name, repo_name, repo_owner, directory, main_branch, preset, slug, created_at, updated_at) \
         VALUES (9401, 'Paused', 'app', 'org', '/', 'main', 'nodejs', 'paused', now(), now())",
        "INSERT INTO environments (id, name, slug, subdomain, host, upstreams, created_at, updated_at, project_id) \
         VALUES (9411, 'production', 'production', 'paused-production', '', '[]', now(), now(), 9401)",
        "INSERT INTO environment_image_sources \
         (project_id, environment_id, registry_host, repository, policy, tag, paused, pause_reason) \
         VALUES (9401, 9411, 'registry.example.test', 'org/app', 'tag', 'latest', true, 'rollback')",
    ] {
        db.execute_unprepared(statement).await?;
    }

    // The public schema as text: its columns, triggers and functions, and the
    // migrations recorded as applied.
    let schema = || {
        let db = &db;
        async move {
            db.query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT format('column %s.%s %s %s %s', table_name, column_name, data_type, \
                               is_nullable, column_default) AS item \
                 FROM information_schema.columns WHERE table_schema = 'public' \
                 UNION ALL \
                 SELECT 'trigger ' || pg_get_triggerdef(t.oid) FROM pg_trigger t \
                 JOIN pg_class c ON c.oid = t.tgrelid \
                 WHERE NOT t.tgisinternal AND c.relnamespace = 'public'::regnamespace \
                 UNION ALL \
                 SELECT 'function ' || oid::regprocedure::text FROM pg_proc \
                 WHERE pronamespace = 'public'::regnamespace \
                 UNION ALL \
                 SELECT 'applied ' || version FROM seaql_migrations"
                    .to_string(),
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<String>("", "item"))
            .collect::<Result<std::collections::BTreeSet<_>, _>>()
        }
    };
    let image_source = || {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT to_jsonb(s)::text AS row FROM environment_image_sources s \
                 WHERE environment_id = 9411"
                    .to_string(),
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("the image source of environment 9411 is gone"))?
            .try_get::<String>("", "row")
            .map_err(anyhow::Error::from)
        }
    };
    let released_schema = schema().await?;
    let paused = image_source().await?;
    assert!(paused.contains("rollback"), "{paused}");

    // Everything but the new column, to compare before and after.
    let rows = || {
        let db = &db;
        async move {
            db.query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT (to_jsonb(d) - 'trust_confirmed_at')::text AS row \
                 FROM email_domains d ORDER BY id"
                    .to_string(),
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<String>("", "row"))
            .collect::<Result<Vec<_>, _>>()
        }
    };
    let confirmed = || {
        let db = &db;
        async move {
            db.query_all(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT id FROM email_domains WHERE trust_confirmed_at IS NOT NULL ORDER BY id"
                    .to_string(),
            ))
            .await?
            .iter()
            .map(|row| row.try_get::<i32>("", "id"))
            .collect::<Result<Vec<_>, _>>()
        }
    };
    let original = rows().await?;
    assert_eq!(original.len(), 3);

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(rows().await?, original, "the upgrade changes no domain");
    assert!(
        confirmed().await?.is_empty(),
        "no existing domain is confirmed"
    );
    let upgraded_schema = schema().await?;
    db.execute_unprepared("UPDATE email_domains SET trust_confirmed_at = now() WHERE id = 9301")
        .await?;
    assert_eq!(confirmed().await?, [9301]);

    // One step back takes away this change only: every other column, trigger,
    // function, applied migration and stored value stays.
    Migrator::down(&db, Some(1)).await?;
    assert!(!column_exists(&db, "email_domains", "trust_confirmed_at").await?);
    assert_eq!(schema().await?, released_schema);
    assert_eq!(rows().await?, original, "down keeps every domain");
    assert_eq!(image_source().await?, paused, "down keeps other data");

    Migrator::up(&db, Some(1)).await?;
    assert_eq!(schema().await?, upgraded_schema);
    assert_eq!(rows().await?, original);
    assert_eq!(image_source().await?, paused);
    assert!(confirmed().await?.is_empty(), "upgrading again asks again");

    // The trigger works after coming back too: a confirmation needs a
    // verified domain, survives being verified again, and goes with the
    // status even when the statement does not name the column.
    db.execute_unprepared("UPDATE email_domains SET trust_confirmed_at = now()")
        .await?;
    assert_eq!(confirmed().await?, [9301, 9303]);
    db.execute_unprepared(
        "UPDATE email_domains SET status = 'verified', last_verified_at = now() WHERE id = 9301",
    )
    .await?;
    assert_eq!(confirmed().await?, [9301, 9303]);
    for status in ["pending", "failed"] {
        db.execute_unprepared(&format!(
            "UPDATE email_domains SET status = '{status}' WHERE id = 9301"
        ))
        .await?;
        db.execute_unprepared("UPDATE email_domains SET status = 'verified' WHERE id = 9301")
            .await?;
        assert_eq!(confirmed().await?, [9303], "{status}");
        db.execute_unprepared(
            "UPDATE email_domains SET trust_confirmed_at = now() WHERE id = 9301",
        )
        .await?;
    }
    Ok(())
}

/// The environments of the groups stored before the upgrade are found from
/// their events, compressed chunks included, and marked as backfilled.
#[tokio::test]
async fn test_error_group_environments_are_backfilled_and_reverse() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            // Only a missing Docker skips the test; any other startup failure
            // is a broken setup and must stay visible.
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping error group environments migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20261231_000001_create_error_group_environments";
    let before = Migrator::migrations().len() as u32 - steps_back_to(name);
    Migrator::up(&db, Some(before)).await?;
    // Group 1 started in internal and reached production in a chunk that is
    // compressed below; group 2's events are gone; group 3 has no
    // environment. The last three events are orphans, as real installs hold
    // them: of a missing group, a missing environment and another project's.
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
           preset, created_at, updated_at) \
         SELECT n, 'Project ' || n, 'project-' || n, 'repo', 'owner', '/', 'main', 'nextjs', \
           NOW(), NOW() FROM generate_series(9001, 9002) n; \
         INSERT INTO environments (id, name, slug, subdomain, host, upstreams, project_id, \
           is_preview, created_at, updated_at) \
         SELECT e.id, e.name, e.name, e.name || e.id, e.name || e.id, '[]'::json, e.project, \
           FALSE, NOW(), NOW() \
         FROM (VALUES (9101, 'internal', 9001), (9102, 'production', 9001), \
                      (9103, 'production', 9002)) e(id, name, project); \
         INSERT INTO error_groups (id, title, error_type, first_seen, last_seen, total_count, \
           status, project_id, environment_id, created_at, updated_at) \
         SELECT g.id, 'TypeError', 'TypeError', '2026-11-01T00:00:00Z', NOW(), 1, 'unresolved', \
           9001, g.environment, NOW(), NOW() \
         FROM (VALUES (9201, 9101), (9202, 9102), (9203, NULL)) g(id, environment); \
         SET session_replication_role = replica; \
         INSERT INTO error_events (error_group_id, project_id, environment_id, fingerprint_hash, \
           timestamp, exception_type, source, created_at) \
         SELECT e.grp, e.project, e.environment, 'fp', e.at::timestamptz, 'TypeError', 'test', \
           NOW() \
         FROM (VALUES (9201, 9001, 9101, '2026-11-01T00:00:00Z'), \
                      (9201, 9001, 9102, '2026-11-02T00:00:00Z'), \
                      (9201, 9001, 9102, '2026-12-28T00:00:00Z'), \
                      (9203, 9001, NULL, '2026-12-28T00:00:00Z'), \
                      (9299, 9001, 9102, '2026-12-28T00:00:00Z'), \
                      (9201, 9001, 9199, '2026-12-28T00:00:00Z'), \
                      (9201, 9002, 9103, '2026-12-28T00:00:00Z')) e(grp, project, environment, at); \
         SET session_replication_role = DEFAULT; \
         SELECT compress_chunk(c) FROM show_chunks('error_events', older_than => \
           '2026-12-01T00:00:00Z'::timestamptz) c",
    )
    .await?;

    let pairs = || async {
        db.query_all(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT error_group_id, environment_id, to_char(first_seen AT TIME ZONE 'UTC', \
               'YYYY-MM-DD') AS first_seen, backfilled \
             FROM error_group_environments ORDER BY 1, 2"
                .to_string(),
        ))
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<i32>("", "error_group_id")?,
                row.try_get::<i32>("", "environment_id")?,
                row.try_get::<String>("", "first_seen")?,
                row.try_get::<bool>("", "backfilled")?,
            ))
        })
        .collect::<Result<Vec<_>, sea_orm::DbErr>>()
    };
    let expected = [
        (9201, 9101, "2026-11-01".to_string(), true),
        (9201, 9102, "2026-11-02".to_string(), true),
        (9202, 9102, "2026-11-01".to_string(), true),
    ];
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(pairs().await?, expected);

    Migrator::down(&db, Some(1)).await?;
    Migrator::up(&db, Some(1)).await?;
    assert_eq!(
        pairs().await?,
        expected,
        "running it again rebuilds the rows"
    );

    // The rows go with their environment and with their group.
    db.execute_unprepared(
        "DELETE FROM environments WHERE id = 9101; DELETE FROM error_groups WHERE id = 9202",
    )
    .await?;
    assert_eq!(pairs().await?, expected[1..2]);
    Ok(())
}

/// ADR-143: an upgrade opens nothing, the database settles who has a port,
/// and a claim goes with the environment and the server it is on.
#[tokio::test]
async fn test_public_ports_migration_up_down_up() -> anyhow::Result<()> {
    if external_db_configured() {
        return Ok(());
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(postgres_ready_wait_for())
        .with_exposed_port(ContainerPort::Tcp(5432))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(CONTAINER_STARTUP_TIMEOUT)
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            if !temps_test_utils::docker_available().await {
                eprintln!("Skipping public ports migration test: Docker unavailable");
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let db = connect_with_retries(&format!(
        "postgresql://postgres:postgres@localhost:{port}/postgres"
    ))
    .await?;
    let name = "m20270101_000001_public_ports";
    Migrator::up(&db, None).await?;

    let count = |from: &'static str| {
        let db = &db;
        async move {
            db.query_one(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!("SELECT COUNT(*) AS rows FROM {from}"),
            ))
            .await?
            .ok_or_else(|| sea_orm::DbErr::Custom(format!("no count of {from}")))?
            .try_get::<i64>("", "rows")
        }
    };
    let tables = "pg_tables WHERE tablename IN \
        ('public_port_pools', 'workload_public_ports', 'public_port_handovers')";
    assert_eq!(count(tables).await?, 3);
    assert_eq!(count("public_port_pools").await?, 0);

    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
           preset, created_at, updated_at) \
         VALUES (9001, 'Game', 'game', 'repo', 'owner', '/', 'main', 'dockerfile', NOW(), NOW()); \
         INSERT INTO environments (id, name, slug, subdomain, host, upstreams, project_id, \
           is_preview, created_at, updated_at) \
         SELECT id, name, name, name, name, '[]'::json, 9001, FALSE, NOW(), NOW() \
         FROM (VALUES (9101, 'production'), (9102, 'staging')) e(id, name); \
         INSERT INTO nodes (id, name, token_hash, address, private_address, role, status, \
           labels, capacity) \
         VALUES (9201, 'worker-1', 'h1', '127.0.0.1', '10.0.0.1', 'worker', 'active', '{}', '{}'); \
         INSERT INTO public_port_pools (node_id, ranges) VALUES (NULL, '[]'), (9201, '[]')",
    )
    .await?;
    let claim = |environment: i32, node: &'static str, transport: &'static str, port: i32| {
        let db = &db;
        async move {
            db.execute_unprepared(&format!(
                "INSERT INTO workload_public_ports (workload_kind, workload_id, project_id, \
                   environment_id, node_id, transport, public_port, container_port, name) \
                 VALUES ('deployment', {environment}, 9001, {environment}, {node}, \
                   '{transport}', {port}, 7777, 'game')"
            ))
            .await
        }
    };
    // One pool per server, the control plane (NULL) included.
    assert!(db
        .execute_unprepared("INSERT INTO public_port_pools (node_id) VALUES (NULL)")
        .await
        .is_err());
    // A port is one workload's per server and protocol.
    claim(9101, "NULL", "udp", 7777).await?;
    assert!(claim(9102, "NULL", "udp", 7777).await.is_err());
    claim(9102, "NULL", "tcp", 7777).await?;
    claim(9102, "9201", "udp", 7777).await?;
    assert!(claim(9101, "9201", "sctp", 7778).await.is_err());
    assert!(claim(9101, "9201", "udp", 70000).await.is_err());

    db.execute_unprepared("DELETE FROM environments WHERE id = 9101")
        .await?;
    assert_eq!(count("workload_public_ports").await?, 2);
    db.execute_unprepared("DELETE FROM nodes WHERE id = 9201")
        .await?;
    assert_eq!(count("workload_public_ports").await?, 1);
    assert_eq!(count("public_port_pools").await?, 1);

    roll_back_through(&db, name).await?;
    assert_eq!(count(tables).await?, 0);
    Migrator::up(&db, None).await?;
    assert_eq!(count(tables).await?, 3);
    assert_eq!(count("workload_public_ports").await?, 0);
    Ok(())
}
