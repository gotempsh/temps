// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Restores into real PostgreSQL containers. Each test skips without Docker.

use super::*;
use crate::externalsvc::exec_util::{run_exec, run_exec_as};
use crate::postgres::project_login::ProjectLoginAccess;
use temps_test_containers::TestContainerExt;
use testcontainers::core::Mount;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, Image, ImageExt};

const IMAGE: &str = "gotempsh/postgres-walg:18-bookworm";
const PASSWORD: &str = "restore-test-pw";
const TIMEOUT: Duration = Duration::from_secs(120);

struct Database {
    docker: Docker,
    container: ContainerAsync<GenericImage>,
}

impl Database {
    /// A server whose container can write to its data volume and 1 MiB of
    /// `/tmp`, and nowhere else. `None` without Docker.
    async fn start(image: &str) -> Option<Self> {
        Self::start_with(image, true).await
    }

    async fn start_with(image: &str, readonly_rootfs: bool) -> Option<Self> {
        let docker = match Docker::connect_with_local_defaults() {
            Ok(docker) if docker.ping().await.is_ok() => docker,
            _ => {
                println!("Docker not available, skipping");
                return None;
            }
        };
        crate::utils::pull_image_with_retry(&docker, image, None)
            .await
            .expect("pull");
        let (name, tag) = image.rsplit_once(':').expect("a tag");
        let container = GenericImage::new(name, tag)
            .with_env_var("POSTGRES_PASSWORD", PASSWORD)
            .with_readonly_rootfs(readonly_rootfs)
            .with_mount(Mount::tmpfs_mount("/tmp").with_size("1m"))
            .with_mount(Mount::tmpfs_mount("/var/run/postgresql"))
            .with_test_labels()
            .start()
            .await
            .expect("start PostgreSQL");
        let database = Self { docker, container };
        // Over TCP: the server that initialises the data has no port.
        for _ in 0..120 {
            let ready = ["pg_isready", "-h", "127.0.0.1", "-U", "postgres"];
            if database.exec(&ready).await.is_ok() {
                return Some(database);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("{image} never became ready");
    }

    async fn exec(&self, command: &[&str]) -> Result<String> {
        let command = command.iter().map(|part| String::from(*part)).collect();
        run_exec(&self.docker, self.container.id(), command, None, TIMEOUT)
            .await
            .map(|result| result.output.trim().to_string())
    }

    async fn exec_as(&self, user: &str, command: &[&str]) -> Result<()> {
        let command = command.iter().map(|part| String::from(*part)).collect();
        let container = self.container.id();
        run_exec_as(&self.docker, container, command, None, TIMEOUT, Some(user))
            .await
            .map(|_| ())
    }

    async fn sql(&self, database: &str, sql: &str) -> String {
        self.exec(&[
            "psql",
            "-X",
            "-U",
            "postgres",
            "-d",
            database,
            "-v",
            "ON_ERROR_STOP=1",
            "-tAc",
            sql,
        ])
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    /// The standard output of `command`, byte for byte.
    async fn output(&self, command: &[&str]) -> Vec<u8> {
        let exec = self
            .docker
            .create_exec(
                self.container.id(),
                CreateExecOptions {
                    cmd: Some(command.to_vec()),
                    attach_stdout: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("create exec");
        let StartExecResults::Attached { mut output, .. } =
            self.docker.start_exec(&exec.id, None).await.expect("exec")
        else {
            panic!("detached");
        };
        let mut bytes = Vec::new();
        while let Some(frame) = output.next().await {
            if let LogOutput::StdOut { message } = frame.expect("output") {
                bytes.extend_from_slice(&message);
            }
        }
        bytes
    }

    /// A whole-cluster backup, made by the code that makes them.
    async fn backup(&self) -> Vec<u8> {
        let (chunks, mut received) = tokio::sync::mpsc::channel(16);
        let network = format!("container:{}", self.container.id());
        let name = format!("temps-pg-backup-{}", uuid::Uuid::new_v4());
        let image = self.container.image();
        let body = crate::postgres::backup::pg_dumpall_container(
            &crate::postgres::backup::PgDumpallSidecar {
                image: &format!("{}:{}", image.name(), image.tag()),
                network: &network,
                host: "127.0.0.1",
                port: "5432",
                username: "postgres",
                password: PASSWORD,
                database: "postgres",
            },
        );
        let mut dump = Vec::new();
        let database_bytes = std::sync::atomic::AtomicU64::new(0);
        let (size, ()) = tokio::join!(
            crate::externalsvc::container_dump::stream_container_dump(
                &self.docker,
                &name,
                body,
                chunks,
                &database_bytes,
            ),
            async {
                while let Some(chunk) = received.recv().await {
                    dump.extend_from_slice(&chunk);
                }
            }
        );
        assert_eq!(size.expect("backup"), dump.len() as u64);
        dump
    }

    /// Restore the object `key`, holding `object`, from a store changed by
    /// `setup`, through `docker`.
    async fn restore_through(
        &self,
        docker: &Docker,
        key: &str,
        object: &[u8],
        setup: impl FnOnce(&mut Store),
    ) -> (Result<()>, SharedStore) {
        self.restore_gated(docker, key, object, false, setup, &Gate::default())
            .await
    }

    async fn restore_gated(
        &self,
        docker: &Docker,
        key: &str,
        object: &[u8],
        in_place: bool,
        setup: impl FnOnce(&mut Store),
        gate: &Gate,
    ) -> (Result<()>, SharedStore) {
        let (client, store) = store_with(object, setup).await;
        let result = PostgresService::new("orders".to_string(), Arc::new(docker.clone()))
            .restore_dump(
                &client,
                "backups",
                key,
                i64::try_from(object.len()).ok(),
                &DumpTarget {
                    container: self.container.id(),
                    username: "postgres",
                    password: PASSWORD,
                    in_place,
                    unknown_timeout: Duration::from_secs(2),
                },
                gate,
            )
            .await;
        (result, store)
    }

    /// Restore over the data the database already holds.
    async fn restore_in_place(&self, key: &str, object: &[u8]) -> Result<()> {
        self.restore_gated(&self.docker, key, object, true, |_| {}, &Gate::default())
            .await
            .0
    }

    async fn restore(&self, key: &str, object: &[u8]) -> Result<()> {
        self.restore_through(&self.docker, key, object, |_| {})
            .await
            .0
    }

    /// Rows that hardly compress, so that a backup of them is much larger
    /// than what is checked before a restore starts, and the 1 MiB `/tmp`.
    async fn fill_orders(&self) -> String {
        self.sql("postgres", "CREATE DATABASE orders").await;
        self.sql(
            "orders",
            "CREATE TABLE items (n int PRIMARY KEY, v text);
             INSERT INTO items SELECT n, md5(random()::text) || md5(random()::text)
             FROM generate_series(1, 200000) n;
             CREATE INDEX ON items (v);",
        )
        .await;
        self.orders().await
    }

    async fn orders(&self) -> String {
        self.sql(
            "orders",
            "SELECT count(*) || ':' || md5(string_agg(v, ',' ORDER BY n)) FROM items",
        )
        .await
    }
}

/// A backup far larger than the disk its container may write to outside the
/// database is restored whole, although its download breaks twice; one that
/// is damaged or cut where nothing was checked before never succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_is_restored_without_being_stored_and_never_partly() {
    let Some(database) = Database::start(IMAGE).await else {
        return;
    };
    let orders = database.fill_orders().await;
    assert!(orders.starts_with("200000:"), "{orders}");
    let backup = database.backup().await;
    assert!(backup.len() > HEAD_LIMIT + 1024 * 1024, "{}", backup.len());

    database.sql("orders", "UPDATE items SET v = 'lost'").await;
    let (restored, store) = database
        .restore_through(&database.docker, "db.sql.gz", &backup, |store| {
            store.breaks = VecDeque::from([1_000_000, 4_000_000]);
        })
        .await;
    restored.expect("restored");
    assert_eq!(database.orders().await, orders);
    assert_eq!(requests(&store).len(), 3);

    let mut damaged = backup.clone();
    let near_end = damaged.len() - 100_000;
    damaged[near_end..near_end + 64].fill(0xff);
    let cut = &backup[..backup.len() - 100_000];
    for (what, object) in [("damaged", damaged.as_slice()), ("cut", cut)] {
        let error = database
            .restore_in_place("db.sql.gz", object)
            .await
            .expect_err(what)
            .to_string();
        assert!(error.contains("No data was changed"), "{what}: {error}");
        assert_eq!(database.orders().await, orders, "{what}");
    }
    for (what, object) in [("damaged", damaged.as_slice()), ("cut", cut)] {
        let error = database
            .restore("db.sql.gz", object)
            .await
            .expect_err(what)
            .to_string();
        assert!(error.contains("not fully restored"), "{what}: {error}");
        assert!(
            error.contains("damaged or did not arrive whole")
                && error.contains("only partly restored"),
            "{what}: {error}"
        );
    }

    // The store lost the backup half-way.
    let (failed, _) = database
        .restore_through(&database.docker, "db.sql.gz", &backup, |store| {
            store.breaks = VecDeque::from([5_000_000]);
            store.replaced_by = Some("\"v2\"".to_string());
        })
        .await;
    let error = failed.expect_err("replaced").to_string();
    assert!(error.contains("only partly restored"), "{error}");
    assert!(error.contains("replaced meanwhile"), "{error}");

    // The tool was stopped, so the next restore works.
    database
        .restore_in_place("db.sql.gz", &backup)
        .await
        .expect("again");
    assert_eq!(database.orders().await, orders);

    let archive = database
        .output(&["sh", "-c", "pg_dump -U postgres -Fc orders | gzip -c"])
        .await;
    assert!(
        archive.len() > HEAD_LIMIT + 1024 * 1024,
        "{}",
        archive.len()
    );
    // `pg_restore` loads into the database named after the user.
    database
        .restore("db.pgdump.gz", &archive)
        .await
        .expect("archive");
    let copied = database
        .sql(
            "postgres",
            "SELECT count(*) || ':' || md5(string_agg(v, ',' ORDER BY n)) FROM items",
        )
        .await;
    assert_eq!(copied, orders);
    let cut = &archive[..archive.len() - 100_000];
    database
        .restore("db.pgdump.gz", cut)
        .await
        .expect_err("a cut archive");
}

/// The same with BusyBox's `sh`, `gzip` and `awk`: a cut dump fails, and a
/// restore into a new service that is cancelled ends without its download.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_or_cancelled_restore_ends_on_alpine() {
    let Some(database) = Database::start("postgres:17-alpine").await else {
        return;
    };
    let orders = database.fill_orders().await;
    let backup = database.backup().await;

    let error = database
        .restore("db.sql.gz", &backup[..backup.len() - 100_000])
        .await
        .expect_err("a cut dump")
        .to_string();
    assert!(error.contains("only partly restored"), "{error}");

    database.restore("db.sql.gz", &backup).await.expect("again");
    assert_eq!(database.orders().await, orders);

    // While the store sends no more and the download is retried for long,
    // and while the tool is busy with a dump that arrived whole.
    let busy = gzip(b"SELECT pg_sleep(600);\n");
    for (object, breaks) in [
        (&backup, vec![5_000_000, 0, 0, 0, 0, 0, 0, 0]),
        (&busy, vec![]),
    ] {
        let gate = Arc::new(Gate::default());
        let cancel = gate.clone();
        tokio::spawn(async move {
            while cancel.entered.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancelled.store(true, Ordering::SeqCst);
        });
        let setup = |store: &mut Store| store.breaks = breaks.into();
        let restore =
            database.restore_gated(&database.docker, "db.sql.gz", object, false, setup, &gate);
        let (result, _) = tokio::time::timeout(Duration::from_secs(20), restore)
            .await
            .expect("a cancelled restore ends");
        let error = result.expect_err("cancelled");
        assert!(matches!(error, EngineError::RestoreCancelled(_)), "{error}");
    }
}

/// Before PostgreSQL 16 the logins' restrictions cannot be enforced, so the
/// restore is refused while the databases are still there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_server_refuses_project_logins_before_anything_is_dropped() {
    let Some(database) = Database::start("pgvector/pgvector:pg15").await else {
        return;
    };
    let orders = database.fill_orders().await;
    let login = format!("CREATE ROLE {PROJECT_ROLE} LOGIN");
    database.sql("postgres", &login).await;
    let backup = database.backup().await;

    let error = database
        .restore("db.sql.gz", &backup)
        .await
        .expect_err("project logins")
        .to_string();
    assert!(error.contains("requires PostgreSQL 16 or newer"), "{error}");
    assert_eq!(database.orders().await, orders);

    database
        .sql("postgres", &format!("DROP ROLE {PROJECT_ROLE}"))
        .await;
    let backup = database.backup().await;
    database.sql("orders", "TRUNCATE items").await;
    database
        .restore("db.sql.gz", &backup)
        .await
        .expect("no project logins");
    assert_eq!(database.orders().await, orders);
}

/// The daemon's Unix socket, when it has one.
fn docker_socket() -> Option<String> {
    #[allow(
        clippy::disallowed_methods,
        reason = "test: the daemon the Docker client itself connects to"
    )]
    let host = std::env::var("DOCKER_HOST").unwrap_or_default();
    match host.strip_prefix("unix://") {
        Some(path) => Some(path.to_string()),
        None if host.is_empty() => Some("/var/run/docker.sock".to_string()),
        None => None,
    }
}

/// Forwards connections to the Docker daemon, and cuts one that starts an
/// exec once it carried `limit` bytes to it. `None` when the daemon has no
/// Unix socket.
async fn docker_cut_after(limit: usize) -> Option<Docker> {
    let socket = docker_socket()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut daemon = tokio::net::UnixStream::connect(&socket)
                .await
                .expect("the daemon");
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut request = vec![0; 16 * 1024];
                let read = client.read(&mut request).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&request[..read.min(200)]).into_owned();
                if daemon.write_all(&request[..read]).await.is_err() {
                    return;
                }
                if !(line.contains("/exec/") && line.contains("/start ")) {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut daemon).await;
                    return;
                }
                let (from_client, mut to_client) = client.split();
                let (mut from_daemon, mut to_daemon) = daemon.split();
                let mut limited = from_client.take(limit as u64);
                tokio::select! {
                    _ = tokio::io::copy(&mut limited, &mut to_daemon) => {}
                    _ = tokio::io::copy(&mut from_daemon, &mut to_client) => {}
                }
            });
        }
    });
    let url = format!("http://{address}");
    Some(Docker::connect_with_http(&url, 120, bollard::API_DEFAULT_VERSION).expect("a client"))
}

/// The same daemon, except that the connection of an exec breaks soon after its
/// input ended, and that it never says how the exec ended.
async fn docker_silent_about_ends() -> Option<Docker> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let socket = docker_socket()?;
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut daemon = tokio::net::UnixStream::connect(&socket)
                .await
                .expect("the daemon");
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let (mut from_client, mut to_client) = client.split();
                let (mut from_daemon, mut to_daemon) = daemon.split();
                let requests = async {
                    let mut request = vec![0; 16 * 1024];
                    while let Ok(read @ 1..) = from_client.read(&mut request).await {
                        let line = String::from_utf8_lossy(&request[..read.min(200)]).into_owned();
                        let line = line.lines().next().unwrap_or_default();
                        if line.contains("/exec/") && line.contains("/json") {
                            return;
                        }
                        if to_daemon.write_all(&request[..read]).await.is_err() {
                            return;
                        }
                    }
                    // The input ended: the connection breaks before the output does.
                    let _ = to_daemon.shutdown().await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                };
                tokio::select! {
                    () = requests => {}
                    _ = tokio::io::copy(&mut from_daemon, &mut to_client) => {}
                }
            });
        }
    });
    let url = format!("http://{address}");
    Some(Docker::connect_with_http(&url, 120, bollard::API_DEFAULT_VERSION).expect("a client"))
}

/// The end of a broken connection looks like the end of the dump: the restore
/// must fail, only once the replay really ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_whose_connection_to_docker_breaks_fails() {
    let Some(database) = Database::start(IMAGE).await else {
        return;
    };
    let Some(docker) = docker_cut_after(5_000_000).await else {
        println!("The Docker daemon has no Unix socket, skipping");
        return;
    };
    let orders = database.fill_orders().await;
    let backup = database.backup().await;

    let restore = database.restore_through(&docker, "db.sql.gz", &backup, |_| {});
    let (result, _) = tokio::time::timeout(TIMEOUT, restore)
        .await
        .expect("the replay ends with its connection");
    let error = result.expect_err("cut").to_string();
    assert!(error.contains("not fully restored"), "{error}");
    let running = database
        .sql(
            "postgres",
            "SELECT count(*) FROM pg_stat_activity
             WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()",
        )
        .await;
    assert_eq!(running, "0", "the replay is still running");

    database.restore("db.sql.gz", &backup).await.expect("again");
    assert_eq!(database.orders().await, orders);
}

/// What a logical restore promises on a live server: SQL and archives load,
/// a failing statement fails the restore, and a cluster dump replaces a
/// database an application holds open without weakening the project logins'
/// restrictions, also when it fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_dump_restores_stream_into_the_container() {
    let Some(database) = Database::start("postgres:17-alpine").await else {
        return;
    };

    let plain =
        "CREATE TABLE plain_items (n int);\nINSERT INTO plain_items VALUES (1), (2), (3);\n";
    database
        .restore("plain.sql.gz", &gzip(plain.as_bytes()))
        .await
        .expect("a plain dump");
    let count = "SELECT count(*) FROM plain_items";
    assert_eq!(database.sql("postgres", count).await, "3");

    let create = "CREATE TABLE custom_items AS SELECT generate_series(1, 5) AS n";
    database.sql("postgres", create).await;
    let custom = database
        .output(&["pg_dump", "-U", "postgres", "-Fc", "-t", "custom_items"])
        .await;
    database.sql("postgres", "DROP TABLE custom_items").await;
    database
        .restore("custom.pgdump.gz", &gzip(&custom))
        .await
        .expect("an archive");
    let count = "SELECT count(*) FROM custom_items";
    assert_eq!(database.sql("postgres", count).await, "5");

    // ON_ERROR_STOP: a dump whose statement fails fails the restore, and
    // nothing after that statement is applied.
    let failing =
        "CREATE TABLE before_failure (n int);\nSELECT 1/0;\nCREATE TABLE after_failure (n int);\n";
    let error = database
        .restore("failing.sql.gz", &gzip(failing.as_bytes()))
        .await
        .expect_err("a dump with a failing statement restored successfully")
        .to_string();
    assert!(error.contains("psql exited with code 3"), "{error}");
    assert!(error.contains("division by zero"), "{error}");
    let after = "SELECT to_regclass('after_failure') IS NULL";
    assert_eq!(database.sql("postgres", after).await, "t");

    // A whole-cluster dump restores over the live server while an
    // application holds the database open.
    database.sql("postgres", "CREATE DATABASE orders").await;
    let roles = format!(
        "CREATE ROLE temps_project_login_guard NOLOGIN;
         CREATE ROLE {PROJECT_ROLE} LOGIN;
         GRANT temps_project_login_guard TO {PROJECT_ROLE};
         ALTER DATABASE orders OWNER TO {PROJECT_ROLE};"
    );
    database.sql("postgres", &roles).await;
    let create = "CREATE TABLE t AS SELECT generate_series(1, 4) AS n";
    database.sql("orders", create).await;
    let backup = database.backup().await;
    database.sql("orders", "INSERT INTO t VALUES (99)").await;
    let session = database
        .docker
        .create_exec(
            database.container.id(),
            CreateExecOptions {
                cmd: Some(vec![
                    "psql",
                    "-U",
                    "postgres",
                    "-d",
                    "orders",
                    "-c",
                    "SELECT pg_sleep(120)",
                ]),
                ..Default::default()
            },
        )
        .await
        .expect("create the session");
    let detached = bollard::exec::StartExecOptions {
        detach: true,
        ..Default::default()
    };
    database
        .docker
        .start_exec(&session.id, Some(detached))
        .await
        .expect("open the session");
    let open = "SELECT count(*) FROM pg_stat_activity WHERE datname = 'orders'";
    for _ in 0..50 {
        if database.sql("postgres", open).await == "1" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(database.sql("postgres", open).await, "1");
    database
        .restore_in_place("db.sql.gz", &backup)
        .await
        .expect("a cluster dump");
    let rows = "SELECT string_agg(n::text, ',' ORDER BY n) FROM t";
    assert_eq!(database.sql("orders", rows).await, "1,2,3,4");
    let allowed = "SELECT bool_and(datallowconn) FROM pg_database WHERE datname <> 'template0'";
    assert_eq!(database.sql("postgres", allowed).await, "t");

    let assert_restricted = || async {
        for (name, allowed) in [("orders", true), ("postgres", false)] {
            let login = database
                .exec(&[
                    "psql",
                    "-Xw",
                    "-U",
                    PROJECT_ROLE,
                    "-d",
                    name,
                    "-tAc",
                    "SELECT 1",
                ])
                .await;
            match login {
                Ok(_) => assert!(allowed, "the project login reached '{name}'"),
                Err(error) => {
                    let error = error.to_string();
                    assert!(!allowed, "{name}: {error}");
                    assert!(error.contains("pg_hba.conf rejects connection"), "{error}");
                }
            }
        }
    };
    assert_restricted().await;
    let failing = format!("{}\nSELECT 1 / 0;\n", crate::dump_filter::PG_DUMPALL_HEADER);
    database
        .restore("db.sql.gz", &gzip(failing.as_bytes()))
        .await
        .expect_err("an invalid cluster dump restored successfully");
    assert_restricted().await;
}

/// Docker does not say how the replay ended: apps stay locked out while it may
/// still run, that is remembered, and once it ended their access comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_logins_come_back_after_a_replay_whose_end_was_unknown() {
    let Some(database) = Database::start("postgres:17-alpine").await else {
        return;
    };
    let Some(silent) = docker_silent_about_ends().await else {
        println!("The Docker daemon has no Unix socket, skipping");
        return;
    };
    database.sql("postgres", "CREATE DATABASE orders").await;
    let roles = format!(
        "CREATE ROLE temps_project_login_guard NOLOGIN;
         CREATE ROLE {PROJECT_ROLE} LOGIN;
         GRANT temps_project_login_guard TO {PROJECT_ROLE};
         ALTER DATABASE orders OWNER TO {PROJECT_ROLE};"
    );
    database.sql("postgres", &roles).await;
    let backup = database.backup().await;
    let login = || async {
        let connect = [
            "psql",
            "-Xw",
            "-U",
            PROJECT_ROLE,
            "-d",
            "orders",
            "-tAc",
            "SELECT 1",
        ];
        database.exec(&connect).await
    };
    let container = database.container.id();
    let service = PostgresService::new("orders".to_string(), Arc::new(database.docker.clone()));

    // Nothing is replayed when it could not be remembered.
    let gate = Gate {
        records_nothing: true,
        ..Gate::default()
    };
    let (refused, _) = database
        .restore_gated(&database.docker, "db.sql.gz", &backup, true, |_| {}, &gate)
        .await;
    let error = refused.expect_err("not recorded").to_string();
    assert!(error.contains("No data was changed"), "{error}");
    assert!(!service
        .dump_replay_may_run_in(container)
        .await
        .expect("no replay"));

    // A dump whose last statement takes a while, sent whole.
    let mut slow = String::new();
    std::io::Read::read_to_string(
        &mut flate2::read::MultiGzDecoder::new(backup.as_slice()),
        &mut slow,
    )
    .expect("a dump");
    slow.push_str("\nSELECT pg_sleep(20);\n");
    let slow = gzip(slow.as_bytes());
    let gate = Gate::default();
    let restore = database.restore_gated(&silent, "db.sql.gz", &slow, true, |_| {}, &gate);
    // The output of the replay ends for Temps before the replay does.
    let (result, _) = tokio::time::timeout(TIMEOUT, restore)
        .await
        .expect("the restore gives up");
    let error = result.expect_err("an unknown end").to_string();
    assert!(error.contains("may still be running"), "{error}");
    assert!(error.contains("project login"), "{error}");
    let recorded = gate.login_rules.lock().expect("rules").clone();
    assert_eq!(recorded, [LoginRules::Removed]);
    login().await.expect_err("the rules are gone");

    // Whoever asks, no login is opened next to a running replay.
    let running = service.dump_replay_may_run_in(container).await;
    assert!(running.expect("the container answers"), "it ended early");
    let error = ProjectLoginAccess::restore_database_rules(
        &database.docker,
        container,
        "postgres",
        PASSWORD,
        "postgres",
    )
    .await
    .expect_err("the replay is running")
    .to_string();
    assert!(error.contains("may still be writing"), "{error}");
    login().await.expect_err("still closed");

    // Known only from the container itself, so also after a restart of Temps.
    for _ in 0..120 {
        let running = service.dump_replay_may_run_in(container).await;
        if !running.expect("the container answers") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let running = service.dump_replay_may_run_in(container).await;
    assert!(!running.expect("the container answers"), "it never ended");

    // A restore that Temps has no run for starts and ends between the reading of
    // who owns what and the writing of the rules: those are not written.
    let owned = || {
        ProjectLoginAccess::read_owned_databases(
            &database.docker,
            container,
            "postgres",
            PASSWORD,
            "postgres",
        )
    };
    let replay = format!(
        "export TEMPS_RESTORE_START_BY=9999999999\n{}",
        ProjectLoginAccess::locked_dump_command("true")
    );
    for user in ["postgres", "root"] {
        let before = owned().await.expect("the replay ended");
        database
            .exec_as(user, &["sh", "-c", &replay])
            .await
            .expect("another restore");
        let error = ProjectLoginAccess::install_owned_rules(
            &database.docker,
            container,
            "postgres",
            PASSWORD,
            before,
        )
        .await
        .expect_err("written for what was there before")
        .to_string();
        assert!(error.contains("Another restore wrote"), "{user}: {error}");
        login().await.expect_err("still closed");
    }

    ProjectLoginAccess::restore_database_rules(
        &database.docker,
        container,
        "postgres",
        PASSWORD,
        "postgres",
    )
    .await
    .expect("rebuilt");
    login().await.expect("the access is back");

    // The usual restore leaves nothing to do.
    let gate = Gate::default();
    let (restored, _) = database
        .restore_gated(&database.docker, "db.sql.gz", &backup, true, |_| {}, &gate)
        .await;
    restored.expect("restored");
    let recorded = gate.login_rules.lock().expect("rules").clone();
    assert_eq!(recorded, [LoginRules::Removed, LoginRules::Rebuilt]);
    login().await.expect("still there");

    // The dump of one database removes no rules, but nobody else may write while
    // it may be running either.
    let gate = Gate::default();
    let one = gzip(b"SELECT pg_sleep(5);\n");
    let (result, _) = database
        .restore_gated(&silent, "db.sql.gz", &one, true, |_| {}, &gate)
        .await;
    let error = result.expect_err("an unknown end").to_string();
    assert!(error.contains("no restore, import or"), "{error}");
    assert!(!error.contains("project login"), "{error}");
    let recorded = gate.login_rules.lock().expect("rules").clone();
    assert_eq!(recorded, [LoginRules::Removed]);
}

/// A replay is known to run or to have ended from its container alone, and a
/// second one does not start next to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_replay_is_seen_and_keeps_another_out() {
    let Some(database) = Database::start("postgres:17-alpine").await else {
        return;
    };
    let service = PostgresService::new("orders".to_string(), Arc::new(database.docker.clone()));
    let container = database.container.id();
    let command = ProjectLoginAccess::locked_dump_command(
        &ProjectLoginAccess::guarded_cluster_dump_command("sleep 600"),
    );
    let environment = "export PGUSER=postgres PGHOST= TEMPS_RESTORE_HAS_PROJECT_LOGINS=0";

    // One that starts so late that Temps stopped waiting for it does nothing.
    let late = format!("{environment} TEMPS_RESTORE_START_BY=1\n{command}");
    let error = database
        .exec(&["sh", "-c", &late])
        .await
        .expect_err("too late")
        .to_string();
    assert!(error.contains("did not start in time"), "{error}");
    assert!(!service
        .dump_replay_may_run_in(container)
        .await
        .expect("no replay"));

    let replay = format!("{environment} TEMPS_RESTORE_START_BY=9999999999\n{command}");
    let exec = database
        .docker
        .create_exec(
            container,
            CreateExecOptions {
                cmd: Some(vec!["sh", "-c", replay.as_str()]),
                user: Some("postgres"),
                ..Default::default()
            },
        )
        .await
        .expect("create the replay");
    let detached = bollard::exec::StartExecOptions {
        detach: true,
        ..Default::default()
    };
    database
        .docker
        .start_exec(&exec.id, Some(detached))
        .await
        .expect("start the replay");
    let mut running = false;
    for _ in 0..50 {
        running = service
            .dump_replay_may_run_in(container)
            .await
            .expect("the container answers");
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(running, "the replay was not seen");

    let dump = format!(
        "{}\nCREATE ROLE late;\n",
        crate::dump_filter::PG_DUMPALL_HEADER
    );
    // That of a whole server, and that of one database.
    for dump in [dump.as_str(), "CREATE ROLE late;\n"] {
        let error = database
            .restore("db.sql.gz", &gzip(dump.as_bytes()))
            .await
            .expect_err("next to another")
            .to_string();
        assert!(
            error.contains("Another restore is still running"),
            "{error}"
        );
    }
    let late = "SELECT count(*) FROM pg_roles WHERE rolname = 'late'";
    assert_eq!(database.sql("postgres", late).await, "0");

    // A container that went away took its processes with it.
    let absent = format!("temps-test-absent-{}", uuid::Uuid::new_v4());
    assert!(!service
        .dump_replay_may_run_in(&absent)
        .await
        .expect("it does not exist"));
}

/// An image without `flock` runs no replay, so a restore it refused is over. If
/// it counted as running, it would block the service for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_refused_without_flock_is_known_to_have_ended() {
    let Some(database) = Database::start_with("postgres:17-alpine", false).await else {
        return;
    };
    let remove = "rm \"$(command -v flock)\" && ! command -v flock";
    database
        .exec(&["sh", "-c", remove])
        .await
        .expect("an image without flock");

    // That of a whole server, and that of one database.
    let cluster = format!(
        "{}\nCREATE ROLE late;\n",
        crate::dump_filter::PG_DUMPALL_HEADER
    );
    for dump in [cluster.as_str(), "CREATE ROLE late;\n"] {
        let gate = Gate::default();
        let object = gzip(dump.as_bytes());
        let (result, _) = database
            .restore_gated(&database.docker, "db.sql.gz", &object, true, |_| {}, &gate)
            .await;
        let error = result.expect_err("no flock").to_string();
        assert!(error.contains("has no flock command"), "{error}");
        let recorded = gate.login_rules.lock().expect("rules").clone();
        assert_eq!(recorded, [LoginRules::Removed, LoginRules::Rebuilt]);
    }
    let late = "SELECT count(*) FROM pg_roles WHERE rolname = 'late'";
    assert_eq!(database.sql("postgres", late).await, "0");
}
