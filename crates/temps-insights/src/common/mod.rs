// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pieces every insight shares: bounded time windows, pagination, opaque
//! cursors and where this installation keeps its data.

pub mod console;
pub mod cursor;
pub mod storage;
pub mod window;

pub use storage::StorageProfile;
pub use window::{normalize_page, TimeWindow};

/// The `revenue_events` type of a payment, the only rows revenue sums count.
/// Stripe also stores `invoice.paid` and the derived `mrr.realized` for the
/// same money, and `charge.refunded` with a positive amount; counting those
/// would count a payment two or three times and a refund as revenue. The
/// console's revenue reports read cash the same way.
pub(crate) const PAYMENT_EVENT_TYPE: &str = "charge.succeeded";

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

/// A missing (or deleted) project is a 404, not an empty page. Lists call
/// it only when a page comes back empty, so a populated list costs no extra
/// query.
pub async fn ensure_project(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
) -> Result<(), crate::error::InsightsError> {
    use sea_orm::FromQueryResult;
    #[derive(Debug, FromQueryResult)]
    struct Found {
        found: bool,
    }
    let mut b = Binds::default();
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM projects WHERE id = {} AND NOT is_deleted) AS found",
        b.push(project_id)
    );
    let found = Found::find_by_statement(statement(sql, b))
        .one(db)
        .await
        .map_err(crate::error::InsightsError::db(
            project_id,
            "load the project",
        ))?
        .is_some_and(|r| r.found);
    if found {
        Ok(())
    } else {
        Err(crate::error::InsightsError::ProjectNotFound { project_id })
    }
}

/// Refuse `feature` on a project that tracks visitors in cookieless mode,
/// where a visitor lasts one day and cannot be followed across visits. A
/// missing (or deleted) project is a 404.
pub async fn ensure_persistent_identity(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    feature: &'static str,
) -> Result<(), crate::error::InsightsError> {
    use sea_orm::FromQueryResult;
    #[derive(Debug, FromQueryResult)]
    struct ModeRow {
        identity_mode: String,
    }
    let mut b = Binds::default();
    let sql = format!(
        "SELECT analytics_identity_mode::text AS identity_mode FROM projects \
         WHERE id = {} AND NOT is_deleted",
        b.push(project_id)
    );
    let row = ModeRow::find_by_statement(statement(sql, b))
        .one(db)
        .await
        .map_err(crate::error::InsightsError::db(
            project_id,
            "read the identity mode",
        ))?
        .ok_or(crate::error::InsightsError::ProjectNotFound { project_id })?;
    if row.identity_mode == "cookieless" {
        return Err(crate::error::InsightsError::CookielessProject {
            project_id,
            feature,
        });
    }
    Ok(())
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
