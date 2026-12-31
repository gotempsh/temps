// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A real pg_auto_failover member's base backup, on the managed
//! certificate, prepared as a restore prepares it and started as a
//! standalone service. Skips when Docker is unavailable.

use super::*;
use crate::externalsvc::restore_container_state::{restart_count, stopped_container_error};
use crate::postgres::config::default_docker_image;
use crate::postgres::lifecycle::{postgres_container_cmd_serving, postgres_container_env};
use crate::postgres::{PostgresConfig, PostgresInputConfig, PostgresService};
use crate::postgres_cluster_tls::docker_tests::{start_single_data_node, Harness};
use crate::postgres_cluster_tls::{
    server_tls_apply_command, ClusterServerCertificate, CLUSTER_TLS_CERT_ENV, CLUSTER_TLS_KEY_ENV,
};
use bollard::models::{ContainerCreateBody, HostConfig, RestartPolicy, RestartPolicyNameEnum};
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, LogsOptions, StartContainerOptions,
    WaitContainerOptions,
};
use futures::StreamExt;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use temps_core::managed_service_pki::{generate_managed_services_ca, issue_server_certificate};

/// Where the member's base backup is taken, on the member's volume.
const BASE_BACKUP: &str = "/var/lib/postgresql/basebackup";

/// On the data node: a table the application user owns, a member slot
/// (`pgautofailover_standby_9`), and a base backup with a standby's
/// leftovers (`-R`: `standby.signal` and `primary_conninfo`) and the slot,
/// copied in as a backup tool that keeps `pg_replslot` would.
///
/// The keeper drops the slot of a standby its monitor does not know, about
/// once a second. So the slot is copied as soon as it exists, before the base
/// backup, and created again if it was dropped before the copy was whole.
const BACKUP_THE_MEMBER: &str = r#"set -e
P=/var/lib/postgresql/pgdata
gosu postgres psql -X -v ON_ERROR_STOP=1 -p "$NODE_PORT" -d "$POSTGRES_DB" \
  -c "CREATE TABLE restored_rows (v text)" \
  -c "INSERT INTO restored_rows VALUES ('from the cluster')" \
  -c "ALTER TABLE restored_rows OWNER TO \"$POSTGRES_USER\""
SLOT=pgautofailover_standby_9
COPY=/var/lib/postgresql/slot-copy
COPIED=
for ATTEMPT in $(seq 1 20); do
  rm -rf "$COPY"
  gosu postgres psql -X -v ON_ERROR_STOP=1 -p "$NODE_PORT" \
    -c "SELECT pg_create_physical_replication_slot('$SLOT', true)
        WHERE NOT EXISTS (SELECT 1 FROM pg_replication_slots WHERE slot_name = '$SLOT')"
  if cp -a "$P/pg_replslot/$SLOT" "$COPY" && [ -s "$COPY/state" ]; then
    COPIED=1
    break
  fi
done
if [ -z "$COPIED" ]; then
  echo "slot $SLOT could not be copied whole, $ATTEMPT times in a row (the keeper drops it)" >&2
  exit 1
fi
rm -rf /var/lib/postgresql/basebackup
gosu postgres pg_basebackup -p "$NODE_PORT" -D /var/lib/postgresql/basebackup -X stream -R -c fast
mv "$COPY" "/var/lib/postgresql/basebackup/pg_replslot/$SLOT"
chmod -R a+rX /var/lib/postgresql/basebackup
"#;

#[tokio::test]
async fn a_cluster_members_backup_starts_as_a_standalone_service() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    let Some(image) = default_docker_image() else {
        panic!("no default standalone image");
    };
    if !ensure_image(&h, &image).await {
        return;
    }
    let member = start_single_data_node(&mut h, "restore-ha").await;
    let node = member.node.clone();

    // The member serves the managed certificate through the link outside
    // PGDATA, as the reported cluster did.
    let now = chrono::Utc::now();
    let ca = generate_managed_services_ca(now).unwrap();
    let leaf = issue_server_certificate(
        &ca.cert_pem,
        &ca.key_pem,
        &node,
        &["localhost".to_string(), "127.0.0.1".to_string()],
        now,
    )
    .unwrap();
    let material = HashMap::from([
        (CLUSTER_TLS_CERT_ENV.to_string(), leaf.cert_pem.clone()),
        (CLUSTER_TLS_KEY_ENV.to_string(), leaf.key_pem.clone()),
    ]);
    let (code, out) = h
        .exec(
            &node,
            server_tls_apply_command(ClusterServerCertificate::Managed),
            &material,
        )
        .await;
    assert_eq!(code, 0, "apply managed certificate: {out}");

    let (code, out) = h.sh(&node, BACKUP_THE_MEMBER).await;
    assert_eq!(code, 0, "base backup of the member: {out}");
    // The backup names the certificate the member reached through the link.
    let (code, out) = h
        .sh(
            &node,
            &format!("grep -rl tls-current {BASE_BACKUP}/postgresql*.conf"),
        )
        .await;
    assert_eq!(code, 0, "the member's backup names no tls-current: {out}");

    let pgdata = PostgresService::get_pgdata_path(&image).unwrap();
    let recovery = "recovery_target = 'immediate'";
    // WAL comes with the backup (`-X stream`): no archive to fetch from.
    let restore_command = "/bin/false";
    let config: PostgresConfig = serde_json::from_value::<PostgresInputConfig>(serde_json::json!({
        "docker_image": image,
        "password": "standalone-restore-test-password",
    }))
    .unwrap()
    .into();

    // Before: the recovery settings alone, as the restore prepared a
    // backup until now. The server cannot start, and the restore's check
    // reports the crash with the server's own words.
    let before = format!("{node}-before");
    copy_backup_into_standalone_volume(
        &mut h,
        &image,
        &member_volume(&node),
        &before,
        &pgdata,
        &recovery_settings_script(&pgdata, restore_command, recovery),
    )
    .await;
    start_standalone(&mut h, &image, &before, &config, &pgdata).await;
    let deadline = Instant::now() + Duration::from_secs(90);
    let crash = loop {
        if let Some(error) = stopped_container_error(&h.docker, &before, Some(0)).await {
            break error.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "{before} kept running on the member's settings; logs: {}",
            logs(&h, &before).await
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    eprintln!("without the conversion: {crash}");
    assert!(
        crash.contains("could not load server certificate file"),
        "{crash}"
    );
    assert!(crash.contains("tls-current"), "{crash}");
    assert!(!crash.contains("resolve"), "{crash}");

    // After: the restore's full preparation.
    let after = format!("{node}-after");
    copy_backup_into_standalone_volume(
        &mut h,
        &image,
        &member_volume(&node),
        &after,
        &pgdata,
        &restore_preparation_script(&pgdata, restore_command, recovery),
    )
    .await;
    start_standalone(&mut h, &image, &after, &config, &pgdata).await;
    let user = &member.node_env["POSTGRES_USER"];
    let password = &member.node_env["POSTGRES_PASSWORD"];
    let database = &member.node_env["POSTGRES_DB"];
    let query = |sql: &str| {
        format!(
            "PGPASSWORD='{password}' psql -X -At \
             \"host=127.0.0.1 port=5432 user={user} dbname={database} sslmode=disable \
             connect_timeout=5\" -c \"{sql}\""
        )
    };
    let start = Instant::now();
    loop {
        let (code, out) = h.sh(&after, &query("SELECT pg_is_in_recovery()")).await;
        if code == 0 && out.trim() == "f" {
            break;
        }
        if let Some(error) = stopped_container_error(&h.docker, &after, Some(0)).await {
            panic!("the prepared backup did not start: {error}");
        }
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "{after} never finished recovery; last answer: {out}; logs: {}",
            logs(&h, &after).await
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    for (sql, expected) in [
        ("SELECT v FROM restored_rows", "from the cluster"),
        ("SHOW ssl", "off"),
        ("SHOW port", "5432"),
        ("SHOW primary_conninfo", ""),
        ("SHOW synchronous_standby_names", ""),
        ("SELECT count(*) FROM pg_replication_slots", "0"),
    ] {
        let (code, out) = h.sh(&after, &query(sql)).await;
        assert_eq!((code, out.trim()), (0, expected), "{sql}");
    }
    let (code, out) = h
        .sh(
            &after,
            &format!(
                "test ! -e {pgdata}/standby.signal && \
                 ! grep -E 'pgautofailover_|autoctl_node' {pgdata}/pg_hba.conf"
            ),
        )
        .await;
    assert_eq!(code, 0, "member files left: {out}");
    assert_eq!(
        restart_count(&h.docker, &after).await,
        Some(0),
        "{after} restarted"
    );
}

/// A source primary running with `max_connections = 200`, restored into a
/// service configured with the default (100). Recovery as a hot standby
/// refuses fewer connections than the primary had, and the container's
/// `-c max_connections` wins over every file, so the restore reads the
/// source's value from its `pg_control` and starts the server with it.
#[tokio::test]
async fn a_source_with_more_connections_than_the_service_still_recovers() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    let Some(image) = default_docker_image() else {
        panic!("no default standalone image");
    };
    if !ensure_image(&h, &image).await {
        return;
    }
    let prefix = format!(
        "restore-conns-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let pgdata = PostgresService::get_pgdata_path(&image).unwrap();

    // The source: a standalone server with 200 connections and a base
    // backup of it on its volume.
    let source = format!("{prefix}-source");
    h.volumes.push(source.clone());
    h.containers.push(source.clone());
    h.docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(&source).build()),
            ContainerCreateBody {
                image: Some(image.clone()),
                cmd: Some(
                    ["postgres", "-c", "max_connections=200"]
                        .map(String::from)
                        .to_vec(),
                ),
                env: Some(vec![
                    "POSTGRES_PASSWORD=restore-conns-test".to_string(),
                    format!("PGDATA={pgdata}"),
                ]),
                host_config: Some(HostConfig {
                    binds: Some(vec![format!("{source}:/var/lib/postgresql")]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.docker
        .start_container(&source, None::<StartContainerOptions>)
        .await
        .unwrap();
    h.wait_for(
        "source accepting connections",
        Duration::from_secs(120),
        &source,
        "pg_isready -q -h 127.0.0.1 -U postgres",
    )
    .await;
    let (code, out) = h
        .sh(
            &source,
            &format!(
                "set -e; rm -rf {BASE_BACKUP}; \
                 gosu postgres pg_basebackup -D {BASE_BACKUP} -X stream -c fast; \
                 chmod -R a+rX {BASE_BACKUP}"
            ),
        )
        .await;
    assert_eq!(code, 0, "base backup of the source: {out}");

    let recovery = "recovery_target = 'immediate'";
    let configured: PostgresConfig = serde_json::from_value::<PostgresInputConfig>(
        serde_json::json!({ "docker_image": image, "password": "restore-conns-test" }),
    )
    .unwrap()
    .into();
    assert_eq!(configured.max_connections, 100);
    let query = |sql: &str| format!("psql -X -At -h 127.0.0.1 -U postgres -c \"{sql}\"");
    let env_password = |name: &str| format!("export PGPASSWORD=restore-conns-test; {}", name);

    // The preparation reads 200 from the backup's `pg_control`.
    let restored = format!("{prefix}-restored");
    let out = copy_backup_into_standalone_volume(
        &mut h,
        &image,
        &source,
        &restored,
        &pgdata,
        &restore_preparation_script(&pgdata, "/bin/false", recovery),
    )
    .await;
    assert_eq!(source_max_connections(&out), Some(200), "{out}");
    let mut start = configured.clone();
    start.max_connections =
        max_connections_for_recovery(configured.max_connections, source_max_connections(&out));
    start_standalone(&mut h, &image, &restored, &start, &pgdata).await;
    let begun = Instant::now();
    loop {
        let (code, out) = h
            .sh(
                &restored,
                &env_password(&query("SELECT pg_is_in_recovery()")),
            )
            .await;
        if code == 0 && out.trim() == "f" {
            break;
        }
        if let Some(error) = stopped_container_error(&h.docker, &restored, Some(0)).await {
            panic!("the restored server did not start: {error}");
        }
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "{restored} never finished recovery; last answer: {out}; logs: {}",
            logs(&h, &restored).await
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let (code, out) = h
        .sh(&restored, &env_password(&query("SHOW max_connections")))
        .await;
    assert_eq!((code, out.trim()), (0, "200"));

    // Control: the service's own 100, as the restore started it before.
    let lower = format!("{prefix}-lower");
    copy_backup_into_standalone_volume(
        &mut h,
        &image,
        &source,
        &lower,
        &pgdata,
        &restore_preparation_script(&pgdata, "/bin/false", recovery),
    )
    .await;
    start_standalone(&mut h, &image, &lower, &configured, &pgdata).await;
    let begun = Instant::now();
    let refused = loop {
        let text = logs(&h, &lower).await;
        if text.contains("insufficient parameter settings") {
            break text;
        }
        let (code, out) = h
            .sh(&lower, &env_password(&query("SELECT pg_is_in_recovery()")))
            .await;
        assert!(
            !(code == 0 && out.trim() == "f"),
            "{lower} recovered with fewer connections than the source: {text}"
        );
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "{lower} neither recovered nor said why: {text}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    assert!(
        refused.contains("max_connections = 100 is a lower setting than on the primary server"),
        "{refused}"
    );
}

fn member_volume(node: &str) -> String {
    format!("{node}_data")
}

/// Pull `image` when it is missing; `false` (the test skips) when it
/// cannot be.
async fn ensure_image(h: &Harness, image: &str) -> bool {
    if h.docker.inspect_image(image).await.is_ok() {
        return true;
    }
    let (repo, tag) = image.rsplit_once(':').unwrap_or((image, "latest"));
    let mut pull = h.docker.create_image(
        Some(
            CreateImageOptionsBuilder::new()
                .from_image(repo)
                .tag(tag)
                .build(),
        ),
        None,
        None,
    );
    while let Some(step) = pull.next().await {
        if let Err(e) = step {
            eprintln!("Cannot pull {image}, skipping: {e}");
            return false;
        }
    }
    true
}

/// Copy the member's base backup into a new volume `name` at `pgdata`, as
/// the restore swaps it in, then run `prepare` on it as `postgres`: its
/// output.
async fn copy_backup_into_standalone_volume(
    h: &mut Harness,
    image: &str,
    member_volume: &str,
    name: &str,
    pgdata: &str,
    prepare: &str,
) -> String {
    h.volumes.push(name.to_string());
    let helper = format!("{name}-copy");
    let script = format!(
        "set -e\n\
         mkdir -p \"$(dirname {pgdata})\"\n\
         cp -a /member{suffix} {pgdata}\n\
         chown -R postgres:postgres /var/lib/postgresql\n\
         chmod 700 {pgdata}\n\
         gosu postgres sh -c \"$PREPARE\"\n",
        suffix = BASE_BACKUP.trim_start_matches("/var/lib/postgresql"),
    );
    let (code, out) = run_to_completion(
        h,
        &helper,
        ContainerCreateBody {
            image: Some(image.to_string()),
            entrypoint: Some(vec!["bash".to_string(), "-c".to_string(), script]),
            env: Some(vec![format!("PREPARE={prepare}")]),
            host_config: Some(HostConfig {
                binds: Some(vec![
                    format!("{member_volume}:/member:ro"),
                    format!("{name}:/var/lib/postgresql"),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(code, 0, "prepare {name}: {out}");
    out
}

/// Start `name` as a standalone service's container is: its command and
/// environment, its volume, and Docker restarting it when it exits.
async fn start_standalone(
    h: &mut Harness,
    image: &str,
    name: &str,
    config: &PostgresConfig,
    pgdata: &str,
) {
    h.containers.push(name.to_string());
    let body = ContainerCreateBody {
        image: Some(image.to_string()),
        cmd: Some(postgres_container_cmd_serving(config, false, false)),
        env: Some(postgres_container_env(config, pgdata)),
        host_config: Some(HostConfig {
            binds: Some(vec![format!("{name}:/var/lib/postgresql")]),
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::ALWAYS),
                maximum_retry_count: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    h.docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(name).build()),
            body,
        )
        .await
        .unwrap_or_else(|e| panic!("create {name}: {e}"));
    h.docker
        .start_container(name, None::<StartContainerOptions>)
        .await
        .unwrap_or_else(|e| panic!("start {name}: {e}"));
}

/// Run a one-shot container to its end: `(exit code, logs)`.
async fn run_to_completion(
    h: &mut Harness,
    name: &str,
    body: ContainerCreateBody,
) -> (i64, String) {
    h.containers.push(name.to_string());
    h.docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(name).build()),
            body,
        )
        .await
        .unwrap_or_else(|e| panic!("create {name}: {e}"));
    h.docker
        .start_container(name, None::<StartContainerOptions>)
        .await
        .unwrap_or_else(|e| panic!("start {name}: {e}"));
    let mut wait = h.docker.wait_container(name, None::<WaitContainerOptions>);
    let code = match tokio::time::timeout(Duration::from_secs(120), wait.next()).await {
        Ok(Some(Ok(response))) => response.status_code,
        // A non-zero exit arrives as an error carrying the code.
        Ok(Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. }))) => code,
        other => panic!("waiting for {name}: {other:?}"),
    };
    (code, logs(h, name).await)
}

async fn logs(h: &Harness, name: &str) -> String {
    let mut stream = h.docker.logs(
        name,
        Some(LogsOptions {
            stdout: true,
            stderr: true,
            tail: "40".to_string(),
            ..Default::default()
        }),
    );
    let mut text = String::new();
    while let Some(Ok(chunk)) = stream.next().await {
        text.push_str(&chunk.to_string());
    }
    text
}
