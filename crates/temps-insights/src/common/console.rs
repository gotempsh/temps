// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Console routes a `setup_path` points at (ADR-126 D1).
//!
//! A feature that is not set up says where to fix it. The value is a route
//! of the web console, which addresses a project by its slug, so a client
//! can link to it as is; an API path would 404 there.

use sea_orm::{DatabaseConnection, FromQueryResult};
use tracing::warn;

use super::{statement, Binds};

/// Where conversion goals are listed and added. Not the analytics
/// overview: with no events yet it sends the user to the install guide.
pub fn goals(slug: &str) -> String {
    format!("/projects/{slug}/analytics/conversions")
}

/// Where revenue integrations are connected.
pub fn revenue(slug: &str) -> String {
    format!("/projects/{slug}/revenue")
}

/// Where the visitor identity mode (persistent or cookieless) is chosen.
pub fn identity(slug: &str) -> String {
    format!("/projects/{slug}/analytics/settings#visitor-identity")
}

/// Where AI gateway providers are configured.
pub const AI_PROVIDERS: &str = "/settings/ai-providers";

/// The slug of a live project, for building a console route. `None` when
/// the project is gone or the lookup fails: a missing link never fails the
/// answer it decorates.
pub async fn project_slug(db: &DatabaseConnection, project_id: i32) -> Option<String> {
    #[derive(Debug, FromQueryResult)]
    struct SlugRow {
        slug: String,
    }
    let mut b = Binds::default();
    let sql = format!(
        "SELECT slug FROM projects WHERE id = {} AND NOT is_deleted",
        b.push(project_id)
    );
    match SlugRow::find_by_statement(statement(sql, b)).one(db).await {
        Ok(row) => row.map(|r| r.slug),
        Err(e) => {
            warn!(project_id, error = %e, "Failed to read the project slug for a setup link");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_address_the_project_by_slug() {
        assert_eq!(goals("shop"), "/projects/shop/analytics/conversions");
        assert_eq!(revenue("shop"), "/projects/shop/revenue");
        assert_eq!(
            identity("shop"),
            "/projects/shop/analytics/settings#visitor-identity"
        );
        assert_eq!(AI_PROVIDERS, "/settings/ai-providers");
    }
}
