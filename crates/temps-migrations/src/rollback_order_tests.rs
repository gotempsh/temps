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
const ADDED_HERE: &[&str] = &[
    "m20261221_000001_access_data_model_foundation",
    "m20261221_000002_access_data_model_references",
    "m20261221_000003_vault_agent_keys",
];

/// Migrations of other unmerged branches that this branch has merged in.
/// They are not on `main` either, but where they sort is their branch's to
/// check, not this one's.
const MERGED_FROM_OPEN_BRANCHES: &[&str] = &["m20261217_000001_vault_access_events"];

fn not_on_main(name: &str) -> bool {
    ADDED_HERE.contains(&name) || MERGED_FROM_OPEN_BRANCHES.contains(&name)
}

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
    let positions: Vec<usize> = ADDED_HERE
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
        "{ADDED_HERE:?} must run in that order"
    );
    let main_after: Vec<&String> = names[positions[0]..]
        .iter()
        .filter(|name| !not_on_main(name))
        .collect();
    assert!(
        main_after.is_empty(),
        "{main_after:?} from main run after this branch's {ADDED_HERE:?}: rename this \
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

    // Main's schema: every migration main lacks undone, newest first.
    let mut unmerged = 0;
    for migration in migrations.iter().rev() {
        let name = migration.name().to_string();
        if !not_on_main(&name) {
            continue;
        }
        migration.down(&manager).await.unwrap();
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM seaql_migrations WHERE version = $1",
            [name.into()],
        ))
        .await
        .unwrap();
        unmerged += 1;
    }
    assert_eq!(unmerged, ADDED_HERE.len() + MERGED_FROM_OPEN_BRANCHES.len());
    let on_main = applied(db.as_ref()).await;

    Migrator::up(db.as_ref(), None).await.unwrap();
    let upgraded = applied(db.as_ref()).await;
    assert_eq!(
        upgraded.len(),
        on_main.len() + unmerged,
        "the upgrade applies exactly what main lacks"
    );
    Migrator::down(db.as_ref(), Some(1)).await.unwrap();

    let last = ADDED_HERE[ADDED_HERE.len() - 1];
    let expected: Vec<String> = upgraded.into_iter().filter(|name| name != last).collect();
    assert_eq!(
        applied(db.as_ref()).await,
        expected,
        "one step back reverts {last} and nothing else"
    );
    test.cleanup().await;
}
