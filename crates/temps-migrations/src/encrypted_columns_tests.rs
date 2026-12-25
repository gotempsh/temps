// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The registry of encrypted columns (`temps_core::stored_encryption`) against
//! the migrated schema: every column it names exists with the shape it claims,
//! and no column whose name says it holds a secret is left out.

use std::collections::{BTreeMap, BTreeSet};

use sea_orm::{ConnectionTrait, DatabaseBackend, FromQueryResult, Statement};
use temps_core::stored_encryption::{Binding, Placement, ENCRYPTED_COLUMNS, NOT_ENCRYPTED};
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
        let name = format!("{}.{}", entry.table, entry.column);
        let Some(data_type) = type_of(entry.table, entry.column) else {
            problems.push(format!("{name} is registered and does not exist"));
            continue;
        };
        let fits = match entry.placement {
            Placement::Whole(_) => holds_text(data_type),
            Placement::Json(_) => holds_json(data_type),
            Placement::WhenTrue(flag) => {
                holds_text(data_type) && type_of(entry.table, flag) == Some("boolean")
            }
        };
        if !fits {
            problems.push(format!(
                "{name} is {data_type}, which does not fit {:?}",
                entry.placement
            ));
        }
        if matches!(entry.binding, Binding::Row(data) if data.is_empty()) {
            problems.push(format!("{name} does not say what it is bound to"));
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
