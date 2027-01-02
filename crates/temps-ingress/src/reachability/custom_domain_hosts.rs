// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Custom domains looked up by hostname.
//!
//! `project_custom_domains` has one index on the hostname: the unique index
//! on `lower(domain)`. A comparison with the bare column cannot use it, so a
//! lookup written as `domain IN (...)` reads every custom domain of the
//! install. These lookups run for every address an environment has, and
//! every uptime check asks for its environment's addresses.

use sea_orm::sea_query::{Expr, Func};
use sea_orm::{EntityTrait, QueryFilter, Select};
use temps_entities::project_custom_domains;

/// The custom domains whose hostname is one of `hosts` in any letter case,
/// read through the unique index on `lower(domain)`.
///
/// Both sides are lowered by the database, so they are lowered the same way
/// whatever its locale. Callers that need the rows stored exactly as asked,
/// which is what comparing the bare column gave them, keep those with
/// [`named_exactly`].
pub(super) fn custom_domains_named(hosts: &[String]) -> Select<project_custom_domains::Entity> {
    project_custom_domains::Entity::find().filter(
        Expr::expr(Func::lower(Expr::col((
            project_custom_domains::Entity,
            project_custom_domains::Column::Domain,
        ))))
        .is_in(
            hosts
                .iter()
                .map(|host| Func::lower(Expr::val(host.as_str()))),
        ),
    )
}

/// Whether `row` is stored under exactly one of `hosts`, letter case
/// included.
pub(super) fn named_exactly(row: &project_custom_domains::Model, hosts: &[String]) -> bool {
    hosts.contains(&row.domain)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, QueryTrait, Set, Statement,
        TransactionTrait,
    };

    use super::super::service::tests::seed_environment;
    use super::*;

    fn hosts(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn the_lookup_compares_the_lowered_hostname_the_index_stores() {
        let sql = custom_domains_named(&hosts(&["App.Example.Test", "shop.example.test"]))
            .build(DbBackend::Postgres)
            .to_string();

        assert!(
            sql.contains(
                r#"LOWER("project_custom_domains"."domain") IN (LOWER('App.Example.Test'), LOWER('shop.example.test'))"#
            ),
            "{sql}"
        );
    }

    /// No host asked about selects no row, and is still a statement the
    /// database accepts.
    #[test]
    fn a_lookup_of_no_hosts_matches_nothing() {
        let sql = custom_domains_named(&[])
            .build(DbBackend::Postgres)
            .to_string();

        assert!(sql.contains("1 = 2"), "{sql}");
    }

    async fn custom_domain(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        domain: &str,
    ) -> project_custom_domains::Model {
        let now = Utc::now();
        project_custom_domains::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            domain: Set(domain.into()),
            status: Set("active".into()),
            audience: Set("public".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("custom domain")
    }

    /// The rows a lookup returns are the ones comparing the bare column
    /// returned: the hosts asked about, stored exactly so, and never a
    /// neighbour. PostgreSQL can answer it from the hostname index, which it
    /// could not do for the bare column.
    #[tokio::test]
    async fn a_lookup_finds_the_hosts_asked_about_through_the_hostname_index() {
        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            println!("Docker not available, skipping");
            return;
        };
        let db = test_db.connection_arc();
        let (project_id, environment_id) = seed_environment(db.as_ref(), "named-hosts").await;
        let app = custom_domain(db.as_ref(), project_id, environment_id, "app.example.test").await;
        let shop =
            custom_domain(db.as_ref(), project_id, environment_id, "shop.example.test").await;
        let mixed_case =
            custom_domain(db.as_ref(), project_id, environment_id, "Blog.Example.Test").await;
        let neighbour = custom_domain(
            db.as_ref(),
            project_id,
            environment_id,
            "other.example.test",
        )
        .await;

        let asked = hosts(&[
            "app.example.test",
            "shop.example.test",
            "blog.example.test",
            "unknown.example.test",
        ]);
        let rows = custom_domains_named(&asked)
            .all(db.as_ref())
            .await
            .expect("lookup");
        let mut read: Vec<i32> = rows.iter().map(|row| row.id).collect();
        read.sort_unstable();
        assert_eq!(
            read,
            vec![app.id, shop.id, mixed_case.id],
            "the index narrows the read to the hosts asked about, in any case"
        );
        assert!(!read.contains(&neighbour.id));

        let mut exact: Vec<i32> = rows
            .iter()
            .filter(|row| named_exactly(row, &asked))
            .map(|row| row.id)
            .collect();
        exact.sort_unstable();
        assert_eq!(
            exact,
            vec![app.id, shop.id],
            "a domain stored in another case is not the host asked about, as before"
        );

        // On a table this small PostgreSQL prefers a scan whatever the
        // predicate, so ask what it can do without one.
        let plan_of = |lookup: Select<project_custom_domains::Entity>| {
            let db = db.clone();
            async move {
                let txn = db.begin().await.expect("begin");
                txn.execute_unprepared("SET LOCAL enable_seqscan = off")
                    .await
                    .expect("planner setting");
                let explain = format!("EXPLAIN {}", lookup.build(DbBackend::Postgres));
                txn.query_all(Statement::from_string(DbBackend::Postgres, explain))
                    .await
                    .expect("explain")
                    .iter()
                    .map(|row| row.try_get_by_index::<String>(0).expect("plan line"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        let plan = plan_of(custom_domains_named(&asked)).await;
        assert!(
            plan.contains("idx_project_custom_domains_unique_hostname"),
            "the lookup must be answerable from the hostname index:\n{plan}"
        );
        let bare_column = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.is_in(asked.clone()));
        let plan = plan_of(bare_column).await;
        assert!(
            !plan.contains("idx_project_custom_domains_unique_hostname"),
            "a comparison with the bare column cannot use that index:\n{plan}"
        );
    }
}
