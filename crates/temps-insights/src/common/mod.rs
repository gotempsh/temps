// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pieces every insight shares: bounded time windows, pagination, opaque
//! cursors and where this installation keeps its data.

pub mod cursor;
pub mod storage;
pub mod window;

pub use storage::StorageProfile;
pub use window::{normalize_page, TimeWindow};

/// Positional parameters of one raw statement.
#[derive(Debug, Default, Clone)]
pub struct Binds {
    pub values: Vec<sea_orm::Value>,
}

impl Binds {
    /// Bind `value` and return its placeholder.
    pub fn push(&mut self, value: impl Into<sea_orm::Value>) -> String {
        self.values.push(value.into());
        format!("${}", self.values.len())
    }

    /// The placeholder the next bound value will get.
    pub fn next_index(&self) -> usize {
        self.values.len() + 1
    }

    /// Append values rendered elsewhere starting at [`Self::next_index`].
    pub fn extend(&mut self, values: Vec<sea_orm::Value>) {
        self.values.extend(values);
    }
}

/// Run a raw PostgreSQL statement built with [`Binds`].
pub fn statement(sql: impl Into<String>, binds: Binds) -> sea_orm::Statement {
    sea_orm::Statement::from_sql_and_values(sea_orm::DatabaseBackend::Postgres, sql, binds.values)
}

/// Percent-encode a query-string value (RFC 3986 unreserved kept).
pub(crate) fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}
