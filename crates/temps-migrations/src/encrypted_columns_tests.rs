// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The registry of encrypted columns (`temps_core::stored_encryption`) against
//! the migrated schema: every column it names exists with the shape it claims,
//! and no column whose name says it holds a secret is left out.

use std::collections::{BTreeMap, BTreeSet};

use sea_orm::{ConnectionTrait, DatabaseBackend, FromQueryResult, Statement};
use temps_core::stored_encryption::{Binding, ENCRYPTED_COLUMNS, NOT_ENCRYPTED};
use temps_test_utils::TestDatabase;

#[derive(Debug, FromQueryResult)]
struct SchemaColumn {
    table_name: String,
    column_name: String,
    data_type: String,
}

/// A migrated database, or `None` when there is none to use here.
async fn migrated_database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            None
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    }
}

/// The columns of the base tables in the test's schema. Views repeat columns
/// of the tables below them.
async fn schema(db: &impl ConnectionTrait) -> BTreeMap<(String, String), String> {
    SchemaColumn::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT c.table_name::text, c.column_name::text, c.data_type::text \
         FROM information_schema.columns c \
         JOIN information_schema.tables t USING (table_schema, table_name) \
         WHERE c.table_schema = current_schema() AND t.table_type = 'BASE TABLE'",
    ))
    .all(db)
    .await
    .expect("the schema's columns are readable")
    .into_iter()
    .map(|column| ((column.table_name, column.column_name), column.data_type))
    .collect()
}

fn holds_text(data_type: &str) -> bool {
    matches!(data_type, "text" | "character varying")
}

fn holds_json(data_type: &str) -> bool {
    matches!(data_type, "json" | "jsonb")
}

/// Whether a column's name says it holds a secret.
fn names_a_secret(column: &str) -> bool {
    const WORDS: &[&str] = &[
        "encrypt",
        "secret",
        "token",
        "password",
        "credential",
        "cipher",
        "private_key",
        "salt",
        "sealed",
        "wrapped",
        "verifier",
        "signing",
        "api_key",
        "recovery_code",
    ];
    WORDS.iter().any(|word| column.contains(word))
}

#[tokio::test]
async fn the_registry_of_encrypted_columns_matches_the_schema() {
    let Some(database) = migrated_database().await else {
        return;
    };
    let columns = schema(database.connection()).await;
    let type_of = |table: &str, column: &str| {
        columns
            .get(&(table.to_string(), column.to_string()))
            .map(String::as_str)
    };

    let mut problems = Vec::new();
    for entry in ENCRYPTED_COLUMNS {
        problems.extend(entry.misfit(|column| type_of(entry.table, column)));
        if matches!(entry.binding, Binding::Row(data) if data.is_empty()) {
            problems.push(format!(
                "{}.{} does not say what it is bound to",
                entry.table, entry.column
            ));
        }
    }

    for (table, column, _) in NOT_ENCRYPTED {
        if type_of(table, column).is_none() {
            problems.push(format!(
                "{table}.{column} is listed as not encrypted and does not exist"
            ));
        }
    }

    let accounted: BTreeSet<(&str, &str)> = ENCRYPTED_COLUMNS
        .iter()
        .map(|entry| (entry.table, entry.column))
        .chain(
            NOT_ENCRYPTED
                .iter()
                .map(|(table, column, _)| (*table, *column)),
        )
        .collect();
    for ((table, column), data_type) in &columns {
        let holds_a_value = holds_text(data_type) || holds_json(data_type) || data_type == "bytea";
        if holds_a_value
            && names_a_secret(column)
            && !accounted.contains(&(table.as_str(), column.as_str()))
        {
            problems.push(format!(
                "{table}.{column} has the name of a secret: add it to ENCRYPTED_COLUMNS, or to \
                 NOT_ENCRYPTED with the reason, in crates/temps-core/src/encryption/stored.rs"
            ));
        }
    }

    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A value is rewritten by the primary key of its row.
#[tokio::test]
async fn every_encrypted_column_is_in_a_table_with_a_primary_key() {
    #[derive(FromQueryResult)]
    struct Keyed {
        table_name: String,
    }
    let Some(database) = migrated_database().await else {
        return;
    };
    let keyed: BTreeSet<String> = Keyed::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT table_name::text FROM information_schema.table_constraints \
         WHERE table_schema = current_schema() AND constraint_type = 'PRIMARY KEY'",
    ))
    .all(database.connection())
    .await
    .expect("the schema's primary keys are readable")
    .into_iter()
    .map(|row| row.table_name)
    .collect();
    let unkeyed: BTreeSet<&str> = ENCRYPTED_COLUMNS
        .iter()
        .map(|entry| entry.table)
        .filter(|table| !keyed.contains(*table))
        .collect();
    assert!(
        unkeyed.is_empty(),
        "encrypted values in tables without a primary key: {unkeyed:?}"
    );
}

/// The triggers that run when a row with an encrypted column is updated, and why
/// encrypting the value again does no harm there.
const TRIGGERS: &[(&str, &str, &str)] = &[
    (
        "access_services",
        "access_service_revision_history",
        "reacts to other columns only",
    ),
    (
        "access_services",
        "sandbox_access_service_revision",
        "skips it (`m20261226_000002`)",
    ),
    (
        "cloudflare_access_providers",
        "cloudflare_access_keys",
        "reacts to other columns only",
    ),
    (
        "domains",
        "domains_status_page_route_changes",
        "reacts to other columns only",
    ),
    (
        "env_vars",
        "env_var_history_changed",
        "skips it (`m20261225_000032`)",
    ),
    (
        "env_vars",
        "http_checks_credential_rotated",
        "skips it (`m20261225_000032`)",
    ),
    (
        "external_services",
        "external_services_network_policy_revision",
        "reacts to other columns only",
    ),
    (
        "http_checks",
        "env_check_history_changed",
        "skips it (`m20261226_000002`)",
    ),
    (
        "nodes",
        "nodes_network_policy_revision",
        "reacts to other columns only",
    ),
    (
        "nodes",
        "private_ingress_keep_node_id",
        "reacts to other columns only",
    ),
    (
        "projects",
        "internal_access_grants_project_deleted",
        "reacts to other columns only",
    ),
    (
        "projects",
        "internal_access_sandbox_grants_project_deleted",
        "reacts to other columns only",
    ),
    (
        "projects",
        "projects_route_change_trigger",
        "reacts to other columns only",
    ),
    (
        "projects",
        "shield_project_mode_changed",
        "reacts to other columns only",
    ),
    (
        "sandbox_access_authorities",
        "sandbox_access_authority_wakeup",
        "reacts to other columns only",
    ),
    (
        "secrets",
        "secret_history_changed",
        "skips it (`m20261226_000002`)",
    ),
    (
        "settings",
        "settings_change_trigger",
        "processes read the settings again, which change in nothing else",
    ),
    (
        "settings",
        "settings_changes_trigger",
        "processes read the settings again, which change in nothing else",
    ),
    (
        "users",
        "gate_revocation_users",
        "reacts to other columns only",
    ),
    (
        "users",
        "users_track_mfa_enrollment",
        "reacts to other columns only",
    ),
];

/// Encrypting a value again is an update like any other to a trigger, which can
/// take it for a new secret: record a change, or check a credential again.
#[tokio::test]
async fn every_trigger_on_an_encrypted_column_is_accounted_for() {
    #[derive(FromQueryResult)]
    struct Trigger {
        table_name: String,
        name: String,
    }
    let Some(database) = migrated_database().await else {
        return;
    };
    let encrypted: BTreeSet<&str> = ENCRYPTED_COLUMNS.iter().map(|entry| entry.table).collect();
    let found: BTreeSet<(String, String)> = Trigger::find_by_statement(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT c.relname::text AS table_name, t.tgname::text AS name \
         FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND NOT t.tgisinternal \
           AND t.tgtype & 16 <> 0",
    ))
    .all(database.connection())
    .await
    .expect("the schema's triggers are readable")
    .into_iter()
    .filter(|trigger| encrypted.contains(trigger.table_name.as_str()))
    .map(|trigger| (trigger.table_name, trigger.name))
    .collect();
    let accounted: BTreeSet<(String, String)> = TRIGGERS
        .iter()
        .map(|(table, name, _)| (table.to_string(), name.to_string()))
        .collect();
    assert_eq!(
        found, accounted,
        "a trigger that runs when an encrypted value is updated: say in TRIGGERS why encrypting it \
         again does no harm, and let it skip an update under `temps.reencryption` if it does"
    );
}

/// Going down and up again would forget that the installation seals with data
/// keys. While it does, or a key that seals is stored, `down` changes nothing.
#[tokio::test]
async fn sealing_with_data_keys_cannot_be_undone_by_a_rollback() {
    use sea_orm_migration::{MigrationTrait, SchemaManager};

    let Some(database) = migrated_database().await else {
        return;
    };
    let db = database.connection();
    let manager = SchemaManager::new(db);
    let migration = crate::migration::m20261226_000001_reencryption::Migration;
    let has_started = || async {
        schema(db)
            .await
            .contains_key(&("encryption_installation".into(), "sealing_from".into()))
    };
    let key = |id: &str, purpose: &str| {
        format!(
            "INSERT INTO encryption_data_keys (id, purpose, check_value) \
             VALUES ('{id}', '{purpose}', 'check')"
        )
    };
    let run = |sql: String| async move { db.execute_unprepared(&sql).await.expect("seeded") };

    // The key of the derivations is there at every installation.
    run("DELETE FROM encryption_installation; DELETE FROM encryption_data_keys".into()).await;
    run("INSERT INTO encryption_installation (id, installation_id) VALUES (1, 'one')".into()).await;
    run(key("00000000000000d1", "derivation")).await;

    run("UPDATE encryption_installation SET sealing_from = now()".into()).await;
    let backups = crate::migration::m20261226_000003_data_keys_backup::Migration;
    for migration in [&backups as &dyn MigrationTrait, &migration] {
        let error = migration.down(&manager).await.expect_err("it has started");
        assert!(error.to_string().contains("cannot undo sealing"), "{error}");
        assert!(has_started().await);
    }

    run("UPDATE encryption_installation SET sealing_from = NULL".into()).await;
    run(key("00000000000000c1", "certificates")).await;
    let error = migration.down(&manager).await.expect_err("a key seals");
    assert!(error.to_string().contains("cannot undo sealing"), "{error}");
    assert!(has_started().await);

    run("DELETE FROM encryption_data_keys WHERE id = '00000000000000c1'".into()).await;
    backups.down(&manager).await.expect("nothing to lose");
    migration.down(&manager).await.expect("nothing to lose");
    assert!(!has_started().await);
    migration.up(&manager).await.expect("up again");
    backups.up(&manager).await.expect("up again");
    assert!(has_started().await);
}
