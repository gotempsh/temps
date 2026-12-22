// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for [`super`].

use super::*;

fn runs_server(definition: &str) -> bool {
    let mut process = ServiceProcess::default();
    process.apply(&yaml_serde::from_str(definition).unwrap());
    process.runs_database_server()
}

fn assert_runs(expected: bool, image: &str, settings: &[&str]) {
    for setting in settings {
        let definition = format!("image: {image}\n{setting}\n");
        assert_eq!(runs_server(&definition), expected, "{definition}");
    }
}

#[test]
fn server_images_are_recognised_however_they_are_written() {
    for image in [
        "postgres",
        "postgres:18",
        "library/postgres:18-alpine",
        "docker.io/postgres:18",
        "docker.io/library/postgres:18",
        "public.ecr.aws/docker/library/postgres:18",
        "registry.example.com:5000/postgres",
        "registry.example.com:5000/library/postgres:18",
        "localhost/postgres:18",
        "postgres@sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "postgres:18@sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "postgis/postgis:17-3.5",
        "pgvector/pgvector:pg17",
        "timescale/timescaledb:latest-pg17",
        "timescale/timescaledb-ha:pg17",
        "mysql:8.4",
        "mariadb:11",
        "percona:8.0",
        "percona/percona-server:8.0",
        "redis:7-alpine",
        "valkey/valkey:8",
        "docker.io/valkey/valkey:8",
        "mongo:7",
        "mongodb/mongodb-community-server:7.0-ubi8",
        "memcached:1.6",
    ] {
        assert_runs(true, &format!("\"{image}\""), &[""]);
    }
}

#[test]
fn near_misses_are_not_servers() {
    for image in [
        "my-postgres-backup",
        "postgres-exporter",
        "prometheuscommunity/postgres-exporter",
        "example/postgres",
        "ghcr.io/example/postgres:18",
        "postgres/postgres",
        "example/postgres-backup:postgres",
        "example/tool@postgres",
        "dpage/pgadmin4",
        "adminer",
        "phpmyadmin/phpmyadmin",
        "mongo-express",
        "rediscommander/redis-commander",
        "redis/redisinsight",
        "valkey",
        "registry.example.com:5000/redis/backup",
        "\"\"",
    ] {
        assert_runs(false, image, &[""]);
    }
    // Built from source, and only tagged like the original.
    assert_runs(false, "postgres", &["build: ./db"]);
    assert!(!runs_server("command: postgres"));
}

#[test]
fn commands_that_start_the_server_are_recognised() {
    assert_runs(
        true,
        "postgres:18",
        &[
            "command:",
            "command: postgres",
            "command: postgres -c max_connections=200",
            "command: -c max_connections=200 -c 'shared_buffers=1GB'",
            "command: [\"postgres\", \"-c\", \"config_file=/etc/postgresql.conf\"]",
            "command: [\"-p\", 5433]",
            "command: postgres -p5433 -cmax_connections=200",
            "command: postgres -icDateStyle=ISO -D/data/C",
            "command: -c log_directory=/logs/-C -c application_name=V",
            "command: /usr/local/bin/docker-entrypoint.sh postgres -c fsync=off",
            "command: docker-entrypoint.sh -c fsync=off",
            "command: sh -c 'exec postgres -c max_connections=200'",
            "command: [bash, -c, 'docker-entrypoint.sh postgres']",
            "entrypoint: postgres",
            "entrypoint: [docker-entrypoint.sh]\ncommand: [postgres]",
            "entrypoint: [sh, -c, 'postgres -c fsync=off']",
            "entrypoint: ''\ncommand: postgres",
        ],
    );
    assert_runs(
        true,
        "mysql:8.4",
        &[
            "command: --character-set-server=utf8mb4 --collation-server=utf8mb4_unicode_ci",
            "command: mysqld --max_connections=500",
            "command: [\"mysqld\", \"--skip-name-resolve\"]",
            "command: mysqld -uDB -h/var/lib/DIV",
        ],
    );
    assert_runs(true, "mariadb:11", &["command: mariadbd --verbose"]);
    assert_runs(
        true,
        "redis:7",
        &[
            "command: redis-server --appendonly yes",
            "command: --save 60 1",
            "command: redis-server /usr/local/etc/redis/redis.conf",
            "command: sh -c \"redis-server --requirepass $$REDIS_PASSWORD\"",
            "command: sh -c \"redis-server --requirepass=$${REDIS_PASSWORD} --appendonly yes\"",
            "command: sh -c \"redis-server /etc/$$NAME.conf\"",
        ],
    );
    assert_runs(
        true,
        "valkey/valkey:8",
        &["command: valkey-server --port 7000"],
    );
    assert_runs(
        true,
        "mongo:7",
        &[
            "command: --replSet rs0 --bind_ip_all",
            "command: mongod --auth",
            "command: mongod -vf/etc/hosted.conf",
        ],
    );
    assert_runs(
        true,
        "memcached:1.6",
        &[
            "command: memcached -m 64",
            "command: -m 64",
            "command: memcached -m64 -vv -c1024",
            // The letters of an attached value are not options.
            "command: memcached -umemcache",
            "command: memcached -vumemcache -omodern",
        ],
    );
}

#[test]
fn one_shot_commands_are_not_servers() {
    assert_runs(
        false,
        "postgres:18",
        &[
            "command: pg_dump -h db -f /backup/all.sql",
            "command: psql -h db -f migrate.sql",
            "command: [\"psql\", \"-c\", \"select 1\"]",
            "command: [sh, -c, \"pg_dump -h db > /backup/all.sql\"]",
            "command: sh /backup.sh",
            "command: postgres --version",
            "command: --version",
            "command: postgres -C max_connections",
            "command: [\"postgres\", \"-Cmax_connections\"]",
            "command: -Cmax_connections",
            "command: postgres -iCmax_connections",
            "command: postgres --single app",
            "command: postgresql-check",
            "command: []",
            "command: \"\"",
            "command: \"postgres 'unbalanced\"",
            "command: { run: postgres }",
            "command: [[postgres]]",
            "entrypoint: pg_dump",
            "entrypoint: [psql]\ncommand: [-f, migrate.sql]",
            // The image's own command goes with its entrypoint.
            "entrypoint: docker-entrypoint.sh",
            "entrypoint: []",
            // Not flags of the server: nothing passes them on.
            "entrypoint: ''\ncommand: -c fsync=off",
        ],
    );
    assert_runs(
        false,
        "mysql:8.4",
        &[
            "command: mysqldump -h db app",
            "command: mysqld --initialize-insecure",
            "command: mysqld --initialize_insecure",
            "command: --validate-config",
            "command: mysqld --initialize-i",
            "command: mysqld --daemon",
            "command: mysqld -sD",
            "command: mysqld -I",
            "command: mysqld --print-defaults",
            "command: --print-defaults",
            "command: mysqld --keyring-migration-source=a.so --keyring-migration-destination=b.so",
        ],
    );
    assert_runs(
        false,
        "redis:7",
        &[
            "command: redis-cli -h cache FLUSHALL",
            "command: redis-server --daemonize yes",
            "command: redis-server -v",
        ],
    );
    assert_runs(
        false,
        "mongo:7",
        &[
            "command: mongosh --host db --eval 'rs.initiate()'",
            "command: mongod --fork --logpath /l",
        ],
    );
    assert_runs(
        false,
        "memcached:1.6",
        &[
            "command: memcached -d",
            "command: memcached -vd",
            "command: -dm64",
            "command: memcached --daem",
        ],
    );
}

#[test]
fn a_shell_script_that_does_more_than_start_the_server_is_not_recognised() {
    for script in [
        "postgres --version",
        "postgres & sleep 5; psql -f seed.sql",
        "postgres && true",
        "./prepare.sh; postgres",
        "echo $(postgres)",
        "postgres | tee /log",
        "cd /data\npostgres",
        "PGPORT=1 postgres",
        // The variable can hold an option such as `--version`.
        "postgres $$MODE",
        "postgres \"$${MODE}\" -c fsync=off",
        "postgres --$$MODE",
        "postgres -c fsync=off $$MODE",
        "postgres -i $$MODE",
        "$$SERVER",
        "exec",
        "",
    ] {
        let definition = yaml_serde::to_string(&serde_json::json!({
            "image": "postgres", "command": ["sh", "-c", script]
        }))
        .unwrap();
        assert!(!runs_server(&definition), "{definition}");
    }
    // Other shell options, and arguments after the script, are left alone.
    assert_runs(
        false,
        "postgres",
        &[
            "command: [sh, -ec, postgres]",
            "command: [sh, -c, postgres, extra]",
            "command: [sh, postgres]",
        ],
    );
}

#[test]
fn a_later_document_replaces_only_what_it_sets() {
    let apply = |documents: &[&str]| {
        let mut process = ServiceProcess::default();
        for document in documents {
            process.apply(&yaml_serde::from_str(document).unwrap());
        }
        process.runs_database_server()
    };
    assert!(apply(&["image: postgres:18", "environment: { A: b }"]));
    assert!(!apply(&["image: postgres:18", "command: pg_dump app"]));
    assert!(apply(&[
        "{ image: postgres:18, command: pg_dump app }",
        "command: postgres"
    ]));
    assert!(!apply(&["image: postgres:18", "image: example/app"]));
}
