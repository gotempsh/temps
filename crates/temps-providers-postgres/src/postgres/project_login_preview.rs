// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What switching a database to a scoped login would do, read without
//! changing anything.
//!
//! The switch itself happens during a deployment
//! ([`super::project_login::ProjectLoginServer::prepare`]), where a refusal
//! is a failed deployment. These queries answer the same questions first,
//! with the same object list, so the operator sees the refusal beforehand.

use super::project_login::{ADOPT_DATABASE_OBJECTS, MIN_PROJECT_LOGIN_MAJOR};
use serde::Deserialize;
use std::collections::HashMap;

/// The most objects a preview names. The count beside them is complete.
pub const MAX_LISTED_OBJECTS: usize = 20;

/// The server-wide half of a preview.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServerPreview {
    /// `server_version_num`, such as `180001`.
    pub version: i32,
    /// `pg_hba.conf` is in the data directory, where Temps can guard it.
    pub managed_hba: bool,
    /// The owner of each requested database that exists.
    pub owners: HashMap<String, String>,
    /// The Temps logins that use a requested database through its owner, by
    /// database. Only a handover that did not settle leaves one.
    pub members: HashMap<String, Vec<String>>,
    /// The requested databases marked as templates, which no transfer takes.
    pub templates: Vec<String>,
}

impl ServerPreview {
    pub fn supports_project_logins(&self) -> bool {
        self.version >= MIN_PROJECT_LOGIN_MAJOR as i32 * 10_000
    }
}

/// What one database holds that an ownership transfer concerns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DatabasePreview {
    /// Objects whose owner would change.
    pub transferable: i64,
    /// Objects Temps cannot transfer. Any of them stops the switch.
    pub blocked: i64,
    /// Up to [`MAX_LISTED_OBJECTS`] of the blocked objects, as `type name`.
    pub blocked_objects: Vec<String>,
    /// Installed extensions only the service administrator can update: a
    /// transfer leaves an extension with its owner, and PostgreSQL lets nobody
    /// else update it, trusted or not.
    pub administrator_extensions: Vec<String>,
}

fn literal(value: &str) -> String {
    // E'' reads the same whatever `standard_conforming_strings` is set to.
    format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Version, `pg_hba.conf` layout and the owners of `databases`, as one JSON
/// object. Run while connected to any database of the server.
pub fn server_preview_sql(databases: &[&str]) -> String {
    let names = databases
        .iter()
        .map(|name| literal(name))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT pg_catalog.jsonb_build_object(
            'version', pg_catalog.current_setting('server_version_num')::integer,
            'managed_hba', pg_catalog.current_setting('hba_file')
                = pg_catalog.current_setting('data_directory') || '/pg_hba.conf',
            'owners', coalesce((
                SELECT pg_catalog.jsonb_object_agg(datname, pg_catalog.pg_get_userbyid(datdba))
                FROM pg_catalog.pg_database
                WHERE datname = ANY (ARRAY[{names}]::text[])
            ), '{{}}'::jsonb),
            'members', coalesce((
                SELECT pg_catalog.jsonb_object_agg(datname, logins)
                FROM (
                    SELECT d.datname, pg_catalog.jsonb_agg(child.rolname ORDER BY child.rolname) AS logins
                    FROM pg_catalog.pg_database d
                    JOIN pg_catalog.pg_auth_members m ON m.roleid = d.datdba
                    JOIN pg_catalog.pg_roles child ON child.oid = m.member
                    WHERE d.datname = ANY (ARRAY[{names}]::text[])
                      AND child.rolname ~ '^temps_project_[0-9a-f]{{32}}$'
                    GROUP BY d.datname
                ) shared
            ), '{{}}'::jsonb),
            'templates', coalesce((
                SELECT pg_catalog.jsonb_agg(datname ORDER BY datname)
                FROM pg_catalog.pg_database
                WHERE datistemplate AND datname = ANY (ARRAY[{names}]::text[])
            ), '[]'::jsonb))"
    )
}

/// The objects `owner` holds in the connected database, sorted into what a
/// transfer changes and what stops it, as one JSON object.
pub fn database_preview_sql(owner: &str) -> String {
    // The role is only written into the commands, which are not run or
    // returned. The query is the one the transfer uses.
    let objects = ADOPT_DATABASE_OBJECTS
        .trim_end()
        .trim_end_matches(';')
        .replace("$2", "'preview'")
        // Last, so nothing in the owner's name is replaced again.
        .replace("$1", &literal(owner));
    // An extension the login installed itself is its own to update, which can
    // only be in a database it already owns.
    let previous = literal(owner);
    format!(
        "WITH objects AS ({objects}
        )
        SELECT pg_catalog.jsonb_build_object(
            'transferable', (SELECT count(*) FROM objects WHERE command IS NOT NULL),
            'blocked', (SELECT count(*) FROM objects WHERE command IS NULL),
            'blocked_objects', coalesce((
                SELECT pg_catalog.jsonb_agg(type || ' ' || identity) FROM (
                    SELECT type, identity FROM objects WHERE command IS NULL
                    ORDER BY type, identity LIMIT {MAX_LISTED_OBJECTS}
                ) listed
            ), '[]'::jsonb),
            'administrator_extensions', coalesce((
                SELECT pg_catalog.jsonb_agg(e.extname ORDER BY e.extname)
                FROM pg_catalog.pg_extension e
                JOIN pg_catalog.pg_database d ON d.datname = pg_catalog.current_database()
                WHERE e.extname <> 'plpgsql' AND (
                    e.extowner <> d.datdba
                    OR pg_catalog.pg_get_userbyid(d.datdba) = {previous})
            ), '[]'::jsonb))"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_leave_their_literal() {
        assert_eq!(literal("it's"), "E'it\\'s'");
        assert_eq!(literal("back\\'slash"), "E'back\\\\\\'slash'");
        assert!(server_preview_sql(&["a", "b'c"]).contains("ARRAY[E'a', E'b\\'c']::text[]"));
        // A name that looks like one of the query's own placeholders.
        let placeholder = database_preview_sql("a $2 $1");
        assert_eq!(
            placeholder,
            database_preview_sql("benign").replace("E'benign'", "E'a $2 $1'")
        );
    }

    #[test]
    fn the_preview_reads_the_transfer_list_without_running_it() {
        let sql = database_preview_sql("postgres");
        assert!(sql.contains("rolname = E'postgres'"));
        assert!(!sql.contains("$1") && !sql.contains("$2"));
        // One statement, so nothing after it can run.
        assert!(!sql.contains(';'), "{sql}");
    }

    #[test]
    fn only_postgres_16_and_newer_take_project_logins() {
        let mut server = ServerPreview {
            version: 150_010,
            managed_hba: true,
            owners: HashMap::new(),
            members: HashMap::new(),
            templates: Vec::new(),
        };
        assert!(!server.supports_project_logins());
        server.version = 160_000;
        assert!(server.supports_project_logins());
    }
}
