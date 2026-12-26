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
//!    a member of it, in one transaction. Both can use everything, also what
//!    the other one creates from then on.
//! 2. [`settle_sql`] runs once no container uses the previous login. It
//!    transfers what the previous login created meanwhile, and
//!    [`end_membership_sql`] ends the membership once that was the last
//!    database the two share.
//!
//! The administrator needs no first step to take a database back:
//! [`release_sql`] is all of it, once the containers are gone.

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

/// What `owner` creates in the connected database from now on can be used by
/// `user`, or no longer. A member can use what the role it is in owns, and not
/// the other way round.
fn future_objects(owner: &str, user: &str, allow: bool) -> String {
    let (verb, preposition) = if allow {
        ("GRANT", "TO")
    } else {
        ("REVOKE", "FROM")
    };
    format!(
        "IF (SELECT count(*) FROM pg_catalog.pg_roles WHERE rolname IN ({owner}, {user})) = 2 THEN
        FOREACH kind IN ARRAY ARRAY['TABLES', 'SEQUENCES', 'FUNCTIONS', 'TYPES', 'SCHEMAS'] LOOP
            EXECUTE pg_catalog.format(
                'ALTER DEFAULT PRIVILEGES FOR ROLE %I {verb} ALL ON %s {preposition} %I',
                {owner}, kind, {user});
        END LOOP;
    END IF;"
    )
}

/// Take from `user` what it was granted on single objects of the connected
/// database, which the changed defaults of [`future_objects`] leave behind.
fn revoke_grants(user: &str) -> String {
    format!(
        "IF EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = {user}) THEN
        FOR item IN
            SELECT nspname FROM pg_catalog.pg_namespace
            WHERE nspname !~ '^(pg_|information_schema$)'
        LOOP
            FOREACH kind IN ARRAY ARRAY['TABLES', 'SEQUENCES', 'ROUTINES'] LOOP
                EXECUTE pg_catalog.format('REVOKE ALL ON ALL %s IN SCHEMA %I FROM %I',
                    kind, item.nspname, {user});
            END LOOP;
            EXECUTE pg_catalog.format('REVOKE ALL ON SCHEMA %I FROM %I', item.nspname, {user});
        END LOOP;
    END IF;"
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
    let undo = future_objects(&next, &previous, false);
    let share = future_objects(&previous, &next, true);
    Ok(format!(
        r#"SET LOCAL search_path = pg_catalog;
SET LOCAL lock_timeout = '2s';
DO $handover$
DECLARE
    item record;
    kind text;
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
    {undo}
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
    {share}
END
$handover$;
{ADOPT_DATABASE_CONNECT}"#
    ))
}

/// Transfer what `previous` created in `database` since [`handover_sql`]. Run
/// like it, once no container connects as `previous`. It keeps its access
/// until [`end_membership_sql`].
pub fn settle_sql(database: &str, previous: Uuid, next: Uuid) -> Result<String> {
    PostgresService::validate_database_name(database)?;
    let (previous, next) = (project_role_literal(previous), project_role_literal(next));
    let transfer = transfer_loop(&previous, &next);
    let unshare = future_objects(&previous, &next, false);
    let revoke = revoke_grants(&previous);
    Ok(format!(
        "SET LOCAL search_path = pg_catalog;
SET LOCAL lock_timeout = '2s';
DO $settle$
DECLARE
    item record;
    kind text;
BEGIN
    IF pg_catalog.current_database() <> '{database}' THEN
        RAISE EXCEPTION 'Connected to database % instead of {database}', pg_catalog.current_database();
    END IF;
    {transfer}
    {unshare}
    {revoke}
END
$settle$;"
    ))
}

/// Give `database` and everything `previous` owns in it back to the
/// administrator this runs as, also what a login that handed the database to
/// `previous` created before that settled. Connected to `database`, once no container
/// connects as `previous`, which cannot open it afterwards. The logins in
/// `still_members` stay in `previous`, for another database that they handed
/// to it and still use.
pub fn release_sql(database: &str, previous: Uuid, still_members: &[Uuid]) -> Result<String> {
    PostgresService::validate_database_name(database)?;
    let keep: String = still_members
        .iter()
        .map(|login| format!(", {}", project_role_literal(*login)))
        .collect();
    let previous = project_role_literal(previous);
    let transfer = transfer_loop("login.name", "current_user::text");
    let revoke = revoke_grants("login.name");
    Ok(format!(
        "SET LOCAL search_path = pg_catalog;
SET LOCAL lock_timeout = '2s';
DO $release$
DECLARE
    login record;
    item record;
    kind text;
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_catalog.pg_database
        WHERE datname = pg_catalog.current_database() AND datname = '{database}'
          AND pg_catalog.pg_get_userbyid(datdba) = {previous}
    ) THEN
        RAISE EXCEPTION 'Database % does not belong to the login it is taken back from',
            pg_catalog.current_database();
    END IF;
    EXECUTE pg_catalog.format('ALTER DATABASE %I OWNER TO %I',
        pg_catalog.current_database(), current_user);
    -- A login that handed it this database and never settled is still in it,
    -- and would open whatever it owns next.
    FOR login IN
        SELECT {previous}::text AS name, false AS member
        UNION ALL
        SELECT child.rolname::text, true
        FROM pg_catalog.pg_auth_members m
        JOIN pg_catalog.pg_roles parent ON parent.oid = m.roleid
        JOIN pg_catalog.pg_roles child ON child.oid = m.member
        WHERE parent.rolname = {previous} AND child.rolname ~ '^temps_project_[0-9a-f]{{32}}$'
    LOOP
        {transfer}
        {revoke}
        IF login.member AND login.name NOT IN (''{keep}) THEN
            EXECUTE pg_catalog.format('REVOKE %I FROM %I', {previous}, login.name);
        END IF;
    END LOOP;
END
$release$;"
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
    use super::super::project_login_preview::{server_preview_sql, ServerPreview};
    use super::*;
    use bollard::Docker;
    use std::collections::HashMap;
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
        // The running app is adding a table at that very moment.
        let migrating = server.app(project, "shop_production").await.unwrap();
        migrating
            .batch_execute("BEGIN; CREATE TABLE meanwhile (id int);")
            .await
            .unwrap();
        admin.batch_execute(&handover).await.unwrap();
        migrating.batch_execute("COMMIT").await.unwrap();
        // Running it again takes that along.
        admin.batch_execute(&handover).await.unwrap();
        server.deploy(production, "shop_production").await;
        let new_app = server.app(production, "shop_production").await.unwrap();
        assert_eq!(rows(&new_app, "meanwhile").await, 0);
        let members = || async {
            let read = server_preview_sql(&["shop_production", "shop_preview"]);
            let view: serde_json::Value = admin.query_one(&read, &[]).await.unwrap().get(0);
            let view: ServerPreview = serde_json::from_value(view).unwrap();
            view.members
        };
        assert_eq!(
            members().await,
            HashMap::from([(
                "shop_production".to_string(),
                vec![ProjectLoginAccess::role_name(project)]
            )])
        );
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
        new_app
            .batch_execute(
                "ALTER TABLE orders ADD COLUMN note text;
                 INSERT INTO orders (note) VALUES ('new');",
            )
            .await
            .unwrap();
        assert_eq!(rows(&new_app, "orders").await, 4);
        // Each can use what the other created meanwhile.
        assert_eq!(rows(&new_app, "late").await, 1);
        new_app
            .batch_execute("INSERT INTO late VALUES (2); CREATE TABLE newer (id int);")
            .await
            .unwrap();
        assert_eq!(rows(&old_again, "newer").await, 0);
        // A restore that rebuilds the access rules meanwhile keeps both.
        ProjectLoginAccess::restore_database_rules(
            &server.docker,
            server.container.id(),
            "postgres",
            ADMIN_PASSWORD,
            "postgres",
        )
        .await
        .unwrap();
        assert!(server.app(project, "shop_production").await.is_ok());
        assert!(server.app(project, "shop_preview").await.is_ok());
        // The new login never reaches the other environment.
        assert!(server.app(production, "shop_preview").await.is_err());

        let settle = format!(
            "{}{}",
            settle_sql("shop_production", project, production).unwrap(),
            end_membership_sql(project, production)
        );
        admin.batch_execute(&settle).await.unwrap();
        admin.batch_execute(&settle).await.unwrap();
        assert!(members().await.is_empty());
        assert_eq!(rows(&new_app, "late").await, 2);
        let defaults = "SELECT count(*) FROM pg_default_acl";
        let left: i64 = admin.query_one(defaults, &[]).await.unwrap().get(0);
        assert_eq!(left, 0);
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
        new_app
            .batch_execute("CREATE TABLE undone (id int)")
            .await
            .unwrap();
        assert_eq!(rows(&returned, "undone").await, 0);
        admin.batch_execute(&handover).await.unwrap();
        server.deploy(production, "shop_production").await;
        admin.batch_execute(&settle).await.unwrap();
        assert_eq!(rows(&new_app, "orders").await, 4);
        // Also over the connection it still has, whoever created the table.
        for table in ["orders", "undone"] {
            let read = format!("SELECT * FROM {table}");
            assert!(returned.query(&read, &[]).await.is_err(), "{table}");
        }
    }

    /// Back to the administrator's login, which reaches everything anyway: only
    /// the login that is no longer used changes.
    #[tokio::test]
    async fn a_database_given_back_to_the_administrator_is_closed_to_its_login() {
        let Some(server) = Server::start().await else {
            return;
        };
        let (production, preview) = (Uuid::from_u128(1), Uuid::from_u128(2));
        server.deploy(production, "shop_production").await;
        server.deploy(preview, "shop_preview").await;
        let app = server.app(production, "shop_production").await.unwrap();
        app.batch_execute("CREATE TABLE orders (id int); INSERT INTO orders VALUES (1);")
            .await
            .unwrap();
        let admin = server
            .connect("postgres", ADMIN_PASSWORD, "shop_production")
            .await
            .unwrap();
        // Only from the login it belongs to.
        let other = release_sql("shop_production", preview, &[]).unwrap();
        assert!(admin.batch_execute(&other).await.is_err());

        // The project's login handed it over and that never settled.
        let project = Uuid::from_u128(3);
        server.deploy(project, "shop").await;
        let (member, login) = (
            ProjectLoginAccess::role_name(project),
            ProjectLoginAccess::role_name(production),
        );
        admin
            .batch_execute(&format!(
                "GRANT \"{login}\" TO \"{member}\";
                 CREATE TABLE late (id int); ALTER TABLE late OWNER TO \"{member}\";"
            ))
            .await
            .unwrap();

        // Another database that the project's login handed over has containers
        // that still use it.
        server.deploy(production, "shop_old").await;
        server.deploy(project, "shop").await;
        let old_app = || server.app(project, "shop_old");
        assert!(old_app().await.is_ok());
        let release = |still_members: &[Uuid]| {
            release_sql("shop_production", production, still_members).unwrap()
        };
        admin.batch_execute(&release(&[project])).await.unwrap();
        assert!(old_app().await.is_ok());
        assert!(server.app(project, "shop_production").await.is_err());
        // Without one, nothing is left of the membership.
        admin
            .batch_execute(&format!(
                "ALTER DATABASE shop_production OWNER TO \"{login}\""
            ))
            .await
            .unwrap();
        admin.batch_execute(&release(&[])).await.unwrap();
        let members: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.roleid
                 WHERE r.rolname = $1",
                &[&login],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(members, 0);
        assert!(old_app().await.is_err());
        assert_eq!(rows(&admin, "orders").await, 1);
        assert!(app.query("SELECT * FROM orders", &[]).await.is_err());
        assert!(server.app(production, "shop_production").await.is_err());
        assert!(server.app(preview, "shop_preview").await.is_ok());
        let owned: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_class WHERE pg_get_userbyid(relowner) LIKE 'temps_project_%'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(owned, 0);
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
            assert!(release_sql(name, Uuid::nil(), &[]).is_err());
        }
    }

    #[test]
    fn no_parameter_is_left_in_the_statements() {
        for sql in [
            handover_sql("app", Uuid::nil(), Uuid::from_u128(1)).unwrap(),
            settle_sql("app", Uuid::nil(), Uuid::from_u128(1)).unwrap(),
            release_sql("app", Uuid::nil(), &[Uuid::from_u128(1)]).unwrap(),
        ] {
            assert!(!sql.contains("$1") && !sql.contains("$2"), "{sql}");
        }
    }
}
