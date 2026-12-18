// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A one-step rollback must revert the migration this branch adds last.
//!
//! Sea-ORM rolls back in `Migrator::migrations()` order, not in the order a
//! database applied its migrations. A new migration whose stamp sorts before
//! one already on `main` is applied last on an installation upgrading from
//! `main`, yet `migrate down` reverts the `main` migration that sorts after
//! it instead, dropping what that one added.

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::{MigratorTrait, SchemaManager};

use crate::Migrator;

/// The migrations this branch adds that `main` does not have yet, in the
/// order they run. Drop a name once its pull request has merged.
const NOT_ON_MAIN: &[&str] = &[
    "m20261221_000001_access_data_model_foundation",
    "m20261221_000002_access_data_model_references",
];

async fn applied(db: &impl ConnectionTrait) -> Vec<String> {
    db.query_all(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT version FROM seaql_migrations ORDER BY version",
    ))
    .await
    .unwrap()
    .iter()
    .map(|row| row.try_get::<String>("", "version").unwrap())
    .collect()
}

#[test]
fn this_branch_migrations_run_after_every_migration_on_main() {
    let names: Vec<String> = Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    let positions: Vec<usize> = NOT_ON_MAIN
        .iter()
        .map(|name| {
            names
                .iter()
                .position(|known| known == name)
                .unwrap_or_else(|| panic!("{name} is not a registered migration"))
        })
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "{NOT_ON_MAIN:?} must run in that order"
    );
    let main_after: Vec<&String> = names[positions[0]..]
        .iter()
        .filter(|name| !NOT_ON_MAIN.contains(&name.as_str()))
        .collect();
    assert!(
        main_after.is_empty(),
        "{main_after:?} from main run after this branch's {NOT_ON_MAIN:?}: rename this \
         branch's migrations so their stamps sort after them"
    );
}

#[tokio::test]
async fn rolling_back_one_step_after_upgrading_from_main_reverts_this_branch_last_migration() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping the one-step rollback check: database unavailable");
        return;
    }
    let mut test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let db = test.connection_arc();
    let manager = SchemaManager::new(db.as_ref());
    let migrations = Migrator::migrations();

    // Main's schema: this branch's migrations undone, newest first.
    for name in NOT_ON_MAIN.iter().rev() {
        let migration = migrations
            .iter()
            .find(|migration| migration.name() == *name)
            .unwrap_or_else(|| panic!("{name} is not a registered migration"));
        migration.down(&manager).await.unwrap();
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM seaql_migrations WHERE version = $1",
            [(*name).into()],
        ))
        .await
        .unwrap();
    }
    let on_main = applied(db.as_ref()).await;

    Migrator::up(db.as_ref(), None).await.unwrap();
    assert_eq!(
        applied(db.as_ref()).await.len(),
        on_main.len() + NOT_ON_MAIN.len(),
        "the upgrade applies exactly this branch's migrations"
    );
    Migrator::down(db.as_ref(), Some(1)).await.unwrap();

    let after = applied(db.as_ref()).await;
    let mut expected = on_main.clone();
    expected.extend(
        NOT_ON_MAIN[..NOT_ON_MAIN.len() - 1]
            .iter()
            .map(|name| name.to_string()),
    );
    expected.sort();
    assert_eq!(
        after, expected,
        "one step back reverts {:?} and nothing from main",
        NOT_ON_MAIN.last()
    );
    test.cleanup().await;
}
