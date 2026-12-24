// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Move a database from one Temps login to another while the containers
//! using the first one keep running.
//!
//! The administrator can always reach a database after its owner changed.
//! Another scoped login cannot: the running app would lose its tables the
//! moment the next deployment prepares the database, before that deployment
//! serves anything. So the move has two steps:
//!
//! 1. [`handover_sql`] makes the new login the owner and the previous login
//!    a member of it, in one transaction. Both can use everything.
//! 2. [`settle_sql`] runs once no container uses the previous login. It
//!    transfers what the previous login created meanwhile and ends the
//!    membership.

use super::project_login::{
    project_role_literal, ProjectLoginAccess, ADOPT_DATABASE_CONNECT, ADOPT_DATABASE_OBJECTS,
    COPY_DEFAULT_GRANTS,
};
use super::{PostgresService, Result};
use uuid::Uuid;

fn embed(query: &str, previous: &str, next: &str) -> String {
    query
        .trim_end()
        .trim_end_matches(';')
        .replace("$1", previous)
        .replace("$2", next)
}

/// Transfer every object `previous` owns in the connected database to
/// `next`, or raise before changing anything.
fn transfer_loop(previous: &str, next: &str) -> String {
    let objects = embed(ADOPT_DATABASE_OBJECTS, previous, next);
    format!(
        "FOR item IN {objects}
    LOOP
        IF item.command IS NULL THEN
            RAISE EXCEPTION 'Database % contains % % whose ownership must be transferred by an administrator',
                pg_catalog.current_database(), item.type, item.identity;
        END IF;
        EXECUTE item.command;
    END LOOP;"
    )
}

/// Make `next` the owner of `database` in place of `previous`, which keeps
/// its access. Run as the administrator, connected to `database`, as one
/// simple query, so that it applies completely or not at all. Running it
/// again after it succeeded changes nothing.
///
/// A missing `next` role is created without the right to log in. Preparing
/// the login afterwards checks the role and enables it.
pub fn handover_sql(database: &str, previous: Uuid, next: Uuid) -> Result<String> {
    PostgresService::validate_database_name(database)?;
    let (previous_role, next_role) = (
        ProjectLoginAccess::role_name(previous),
        ProjectLoginAccess::role_name(next),
    );
    let (previous, next) = (project_role_literal(previous), project_role_literal(next));
    let transfer = transfer_loop(&previous, &next);
    let grants = embed(COPY_DEFAULT_GRANTS, &previous, &next);
    Ok(format!(
        r#"SET LOCAL search_path = pg_catalog;
SET LOCAL lock_timeout = '2s';
DO $handover$
DECLARE
    item record;
    owner_name text;
BEGIN
    SELECT pg_catalog.pg_get_userbyid(datdba)::text INTO owner_name
    FROM pg_catalog.pg_database
    WHERE datname = pg_catalog.current_database() AND datname = '{database}' AND NOT datistemplate;
    IF owner_name IS NULL OR owner_name NOT IN ({previous}, {next}) THEN
        RAISE EXCEPTION 'Database % does not belong to the login it is transferred from',
            pg_catalog.current_database();
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = {next}) THEN
        CREATE ROLE "{next_role}" NOLOGIN INHERIT NOSUPERUSER NOCREATEDB
            NOCREATEROLE NOREPLICATION NOBYPASSRLS;
    END IF;
    {transfer}
    IF owner_name = {previous} THEN
        FOR item IN {grants}
        LOOP
            EXECUTE item.command;
        END LOOP;
        EXECUTE 'ALTER DATABASE "{database}" OWNER TO "{next_role}"';
    END IF;
    -- A switch that is undone before it settled left the reverse membership,
    -- and PostgreSQL refuses a circular one.
    IF EXISTS (
        SELECT 1 FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles parent ON parent.oid = m.roleid
        JOIN pg_catalog.pg_roles child ON child.oid = m.member
        WHERE parent.rolname = {previous} AND child.rolname = {next}
    ) THEN
        EXECUTE 'REVOKE "{previous_role}" FROM "{next_role}"';
    END IF;
    IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = {previous}) THEN
        EXECUTE 'GRANT "{next_role}" TO "{previous_role}" WITH INHERIT TRUE, SET FALSE';
    END IF;
END
$handover$;
{ADOPT_DATABASE_CONNECT}"#
    ))
}

/// End what [`handover_sql`] left in place. Run like it, once no container
/// connects as `previous`.
pub fn settle_sql(database: &str, previous: Uuid, next: Uuid) -> Result<String> {
    PostgresService::validate_database_name(database)?;
    let transfer = transfer_loop(&project_role_literal(previous), &project_role_literal(next));
    let revoke = end_membership_sql(previous, next);
    Ok(format!(
        "SET LOCAL search_path = pg_catalog;
SET LOCAL lock_timeout = '2s';
DO $settle$
DECLARE
    item record;
BEGIN
    IF pg_catalog.current_database() <> '{database}' THEN
        RAISE EXCEPTION 'Connected to database % instead of {database}', pg_catalog.current_database();
    END IF;
    {transfer}
END
$settle$;
{revoke}"
    ))
}

/// Take `previous` out of `next`. Enough on its own when the database is
/// gone or belongs to somebody else by now.
pub fn end_membership_sql(previous: Uuid, next: Uuid) -> String {
    let (previous_role, next_role) = (
        ProjectLoginAccess::role_name(previous),
        ProjectLoginAccess::role_name(next),
    );
    let (previous, next) = (project_role_literal(previous), project_role_literal(next));
    format!(
        r#"DO $membership$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles parent ON parent.oid = m.roleid
        JOIN pg_catalog.pg_roles child ON child.oid = m.member
        WHERE parent.rolname = {next} AND child.rolname = {previous}
    ) THEN
        EXECUTE 'REVOKE "{next_role}" FROM "{previous_role}"';
    END IF;
END
$membership$;"#
    )
}

#[cfg(test)]
mod tests {
    use super::super::project_login::{project_login_identity_command, ProjectLoginServer};
    use super::*;
    use bollard::Docker;
    use std::time::Duration;
    use temps_providers_core::externalsvc::exec_util::run_exec_as;
    use temps_test_containers::TestContainerExt;
    use testcontainers::{
        core::{ContainerPort, WaitFor},
        runners::AsyncRunner,
        ContainerAsync, GenericImage, ImageExt,
    };
    use tokio_postgres::{Client, NoTls};

    const ADMIN_PASSWORD: &str = "test-admin-password";
    const APP_PASSWORD: &str = "test-scoped-password";

    struct Server {
        docker: Docker,
        container: ContainerAsync<GenericImage>,
        port: u16,
    }

    impl Server {
        async fn start() -> Option<Self> {
            let Ok(docker) = Docker::connect_with_local_defaults() else {
                eprintln!("Skipping login handover test: Docker client unavailable");
                return None;
            };
            if docker.ping().await.is_err() {
                eprintln!("Skipping login handover test: Docker daemon unavailable");
                return None;
            }
            let container = GenericImage::new("postgres", "18-alpine")
                .with_exposed_port(ContainerPort::Tcp(5432))
                .with_wait_for(WaitFor::message_on_stderr(
                    "database system is ready to accept connections",
                ))
                .with_env_var("POSTGRES_PASSWORD", ADMIN_PASSWORD)
                .with_startup_timeout(Duration::from_secs(120))
                .with_test_labels()
                .start()
                .await
                .unwrap();
            let port = container.get_host_port_ipv4(5432).await.unwrap();
            Some(Self {
                docker,
                container,
                port,
            })
        }

        async fn connect(
            &self,
            user: &str,
            password: &str,
            database: &str,
        ) -> std::result::Result<Client, tokio_postgres::Error> {
            let (client, connection) = tokio_postgres::Config::new()
                .host("127.0.0.1")
                .port(self.port)
                .user(user)
                .password(password)
                .dbname(database)
                .connect_timeout(Duration::from_secs(5))
                .connect(NoTls)
                .await?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok(client)
        }

        async fn app(
            &self,
            login: Uuid,
            database: &str,
        ) -> std::result::Result<Client, tokio_postgres::Error> {
            self.connect(
                &ProjectLoginAccess::role_name(login),
                APP_PASSWORD,
                database,
            )
            .await
        }

        /// What a deployment does for `login`, after any handover.
        async fn deploy(&self, login: Uuid, database: &str) {
            let (command, environment) =
                project_login_identity_command("postgres", ADMIN_PASSWORD, 5432);
            let identity = run_exec_as(
                &self.docker,
                self.container.id(),
                command,
                Some(
                    environment
                        .into_iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect(),
                ),
                Duration::from_secs(30),
                Some("postgres"),
            )
            .await
            .unwrap();
            let identity = identity.output.trim();
            let prepared = ProjectLoginServer {
                service: "test-postgres",
                host: "127.0.0.1",
                port: self.port,
                admin_user: "postgres",
                admin_password: ADMIN_PASSWORD,
                admin_database: "postgres",
            }
            .prepare(database, login, false, identity)
            .await
            .unwrap();
            prepared
                .access
                .install(
                    &self.docker,
                    self.container.id(),
                    "postgres",
                    ADMIN_PASSWORD,
                    5432,
                    Some(identity),
                )
                .await
                .unwrap();
            prepared.enable(APP_PASSWORD).await.unwrap();
        }
    }

    async fn rows(client: &Client, table: &str) -> i64 {
        client
            .query_one(&format!("SELECT count(*) FROM {table}"), &[])
            .await
            .unwrap()
            .get(0)
    }

    #[tokio::test]
    async fn a_running_app_keeps_its_database_until_the_switch_settles() {
        let Some(server) = Server::start().await else {
            return;
        };
        let (project, production) = (Uuid::from_u128(1), Uuid::from_u128(2));
        server.deploy(project, "shop_production").await;
        server.deploy(project, "shop_preview").await;
        let old_app = server.app(project, "shop_production").await.unwrap();
        old_app
            .batch_execute(
                "CREATE TABLE orders (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY);
                 INSERT INTO orders DEFAULT VALUES;",
            )
            .await
            .unwrap();
        let admin = server
            .connect("postgres", ADMIN_PASSWORD, "shop_production")
            .await
            .unwrap();

        let handover = handover_sql("shop_production", project, production).unwrap();
        admin.batch_execute(&handover).await.unwrap();
        // A retried deployment runs it again.
        admin.batch_execute(&handover).await.unwrap();
        server.deploy(production, "shop_production").await;
        // Another environment deploys with the shared login meanwhile.
        server.deploy(project, "shop_preview").await;

        // Both versions of the app work, also over new connections, and the
        // new one can migrate.
        old_app
            .batch_execute("INSERT INTO orders DEFAULT VALUES")
            .await
            .unwrap();
        let old_again = server.app(project, "shop_production").await.unwrap();
        old_again
            .batch_execute(
                "INSERT INTO orders DEFAULT VALUES;
                 CREATE TABLE late (id int); INSERT INTO late VALUES (1);",
            )
            .await
            .unwrap();
        let new_app = server.app(production, "shop_production").await.unwrap();
        new_app
            .batch_execute(
                "ALTER TABLE orders ADD COLUMN note text;
                 INSERT INTO orders (note) VALUES ('new');",
            )
            .await
            .unwrap();
        assert_eq!(rows(&new_app, "orders").await, 4);
        // The new login never reaches the other environment.
        assert!(server.app(production, "shop_preview").await.is_err());

        let settle = settle_sql("shop_production", project, production).unwrap();
        admin.batch_execute(&settle).await.unwrap();
        admin.batch_execute(&settle).await.unwrap();
        assert_eq!(rows(&new_app, "late").await, 1);
        assert!(server.app(project, "shop_production").await.is_err());
        assert!(old_app.query("SELECT * FROM orders", &[]).await.is_err());
        assert!(server.app(project, "shop_preview").await.is_ok());

        // Switching back is the same move in the other direction, and it can
        // be undone before it settles.
        let back = handover_sql("shop_production", production, project).unwrap();
        admin.batch_execute(&back).await.unwrap();
        server.deploy(project, "shop_production").await;
        let returned = server.app(project, "shop_production").await.unwrap();
        assert_eq!(rows(&returned, "orders").await, 4);
        assert_eq!(rows(&new_app, "orders").await, 4);
        admin.batch_execute(&handover).await.unwrap();
        server.deploy(production, "shop_production").await;
        admin.batch_execute(&settle).await.unwrap();
        assert_eq!(rows(&new_app, "orders").await, 4);
        assert!(returned.query("SELECT * FROM orders", &[]).await.is_err());
    }

    #[tokio::test]
    async fn a_database_of_somebody_else_is_never_moved() {
        let Some(server) = Server::start().await else {
            return;
        };
        let (project, environment, neighbour) =
            (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        server.deploy(project, "shop").await;
        server.deploy(neighbour, "other").await;
        let admin = server
            .connect("postgres", ADMIN_PASSWORD, "other")
            .await
            .unwrap();
        for database in ["other", "shop"] {
            // Connected to the neighbour's database, whichever is named.
            assert!(admin
                .batch_execute(&handover_sql(database, project, environment).unwrap())
                .await
                .is_err());
        }
        let owner: String = admin
            .query_one(
                "SELECT pg_get_userbyid(datdba)::text FROM pg_database WHERE datname = 'other'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(owner, ProjectLoginAccess::role_name(neighbour));
        // The failed move created nothing either.
        let leftover = admin
            .query_opt(
                "SELECT 1 FROM pg_roles WHERE rolname = $1",
                &[&ProjectLoginAccess::role_name(environment)],
            )
            .await
            .unwrap();
        assert!(leftover.is_none());
    }

    #[test]
    fn a_database_name_cannot_change_the_statements() {
        for name in ["", "app'; DROP ROLE x; --", "app\"", "app$handover$"] {
            assert!(handover_sql(name, Uuid::nil(), Uuid::from_u128(1)).is_err());
            assert!(settle_sql(name, Uuid::nil(), Uuid::from_u128(1)).is_err());
        }
    }

    #[test]
    fn no_parameter_is_left_in_the_statements() {
        for sql in [
            handover_sql("app", Uuid::nil(), Uuid::from_u128(1)).unwrap(),
            settle_sql("app", Uuid::nil(), Uuid::from_u128(1)).unwrap(),
        ] {
            assert!(!sql.contains("$1") && !sql.contains("$2"), "{sql}");
        }
    }
}
