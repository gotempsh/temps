// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A one-step rollback after upgrading from `main` reverts the newest
//! migration this branch adds, and nothing `main` has; and `main`'s whole
//! migration order is a prefix of this branch's, so every rollback reverts
//! this branch's migrations before any of `main`'s.
//!
//! Sea-ORM rolls back in `Migrator::migrations()` order, not in the order a
//! database applied its migrations. A new migration whose stamp sorts before
//! one already on `main` is applied last on an installation upgrading from
//! `main`, yet `migrate down` reverts the `main` migration that sorts after
//! it instead, dropping what that one added.
//!
//! Which migrations `main` has is read from git (`origin/main`'s tree, which
//! the CI group running this fetches), so nothing here names a branch's
//! migrations. On `main`, or without git, there is nothing to compare and the
//! test says so. Pull requests are also checked without a database by
//! `scripts/check_migration_order.py`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::{MigratorTrait, SchemaManager};

use crate::Migrator;

fn git(directory: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(directory)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The migrations in `origin/main`'s tree, or `None` when git cannot tell.
/// The tree itself, not a merge base, so a shallow checkout with `main`
/// fetched at depth 1 is enough; a migration main gained since this branch
/// left it is simply not in this branch's registry.
fn migrations_on_main() -> Option<BTreeSet<String>> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migration");
    let listing = git(
        &directory,
        &[
            "ls-tree",
            // Without it, entries are filtered by the working directory.
            "--full-tree",
            "--name-only",
            "origin/main:crates/temps-migrations/src/migration",
        ],
    )?;
    let names: BTreeSet<String> = listing
        .lines()
        .filter(|name| name.starts_with('m') && name != &"mod.rs")
        .filter_map(|name| name.strip_suffix(".rs"))
        .map(str::to_string)
        .collect();
    // An empty listing means the path or the ref was not what we expected,
    // not that main has no migrations.
    (!names.is_empty()).then_some(names)
}

/// `main`'s migration order: its migration files with its own
/// `order_exceptions.txt` applied, as its `build.rs` would generate it.
fn order_on_main(on_main: BTreeSet<String>) -> Vec<String> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/migration");
    let exceptions = git(
        &directory,
        &[
            "show",
            &format!(
                "origin/main:crates/temps-migrations/src/migration/{}",
                crate::migration_order::EXCEPTIONS_FILE
            ),
        ],
    )
    .unwrap_or_default();
    let placements = crate::migration_order::parse_exceptions(&exceptions)
        .unwrap_or_else(|error| panic!("origin/main's order exceptions do not parse: {error}"));
    crate::migration_order::order(on_main.into_iter().collect(), &placements)
        .unwrap_or_else(|error| panic!("origin/main's migration order cannot be built: {error}"))
}

/// A migration this branch adds that runs between two of `main`'s is applied
/// last on an installation upgrading from `main`, yet a rollback of two or
/// more steps reverts the `main` one after it first. Checked on the whole
/// order, not only the newest migration, with each side's exceptions. A
/// branch behind `main` lacks `main`'s newest migrations: only the ones it
/// has are compared, and they must be `main`'s first ones, in its order,
/// ahead of every migration the branch adds.
#[test]
fn main_s_migration_order_is_a_prefix_of_this_one() {
    let Some(on_main) = migrations_on_main() else {
        eprintln!(
            "Skipping the migration order prefix check: git cannot list origin/main's migrations"
        );
        return;
    };
    let main_order = order_on_main(on_main.clone());
    let order: Vec<String> = Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    if let Some(position) = misplaced(&main_order, &on_main, &order) {
        panic!(
            "migration {position} is {} here but {} on origin/main: every migration this \
             branch adds must run after all of main's, so give it a stamp later than main's \
             newest and no order exception",
            order[position],
            main_order.get(position).map_or("nothing", String::as_str)
        );
    }
}

/// The first position of `order` that breaks the rule in
/// [`main_s_migration_order_is_a_prefix_of_this_one`], if any.
fn misplaced(main_order: &[String], on_main: &BTreeSet<String>, order: &[String]) -> Option<usize> {
    let shared = order.iter().filter(|name| on_main.contains(*name)).count();
    order
        .iter()
        .take(shared)
        .zip(main_order.iter().take(shared))
        .position(|(here, on_main)| here != on_main)
}

#[test]
fn a_branch_behind_main_is_not_misplaced_but_an_interleaved_migration_is() {
    let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
    let main_order = names(&["m1", "m2", "m3"]);
    let on_main: BTreeSet<String> = main_order.iter().cloned().collect();
    assert_eq!(
        misplaced(&main_order, &on_main, &names(&["m1", "m2", "m3", "n1"])),
        None
    );
    assert_eq!(
        misplaced(&main_order, &on_main, &names(&["m1", "m2"])),
        None,
        "behind main"
    );
    assert_eq!(
        misplaced(&main_order, &on_main, &names(&["m1", "m2", "n1"])),
        None
    );
    assert_eq!(
        misplaced(&main_order, &on_main, &names(&["m1", "n1", "m2"])),
        Some(1)
    );
    assert_eq!(
        misplaced(&main_order, &on_main, &names(&["m2", "m1"])),
        Some(0)
    );
    assert_eq!(
        misplaced(&main_order, &on_main, &names(&["m1", "m3"])),
        Some(1),
        "a gap"
    );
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

#[tokio::test]
async fn rolling_back_one_step_after_upgrading_from_main_reverts_the_newest_added_migration() {
    let Some(on_main) = migrations_on_main() else {
        eprintln!("Skipping the one-step rollback check: git cannot list origin/main's migrations");
        return;
    };
    let migrations = Migrator::migrations();
    let added: Vec<String> = migrations
        .iter()
        .map(|migration| migration.name().to_string())
        .filter(|name| !on_main.contains(name))
        .collect();
    let Some(newest) = added.last().cloned() else {
        eprintln!("Skipping the one-step rollback check: every migration is on origin/main");
        return;
    };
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

    // Main's schema: every migration main lacks undone, newest first.
    for migration in migrations.iter().rev() {
        let name = migration.name().to_string();
        if on_main.contains(&name) {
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
    }

    Migrator::up(db.as_ref(), None).await.unwrap();
    let upgraded = applied(db.as_ref()).await;
    Migrator::down(db.as_ref(), Some(1)).await.unwrap();
    let after = applied(db.as_ref()).await;

    let reverted: Vec<&String> = upgraded
        .iter()
        .filter(|name| !after.contains(name))
        .collect();
    assert_eq!(
        reverted,
        [&newest],
        "one step back after upgrading from origin/main must revert {newest}, the newest \
         migration it lacks; a migration that reverts instead sorts after it, so rename \
         this branch's migrations past it"
    );
    test.cleanup().await;
}
