// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The fence scripts against a real PostgreSQL. Skips without Docker.

use std::time::Duration;

use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::ContainerCreateBody;
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, CreateImageOptionsBuilder, RemoveContainerOptionsBuilder,
};
use bollard::Docker;
use futures::{FutureExt, StreamExt};

use super::fence::{
    fence_script, parse_fence, parse_restore, parse_unfence, restore_if_fenced_script,
    unfence_script, FenceReport, FenceToken, RestoreOutcome, LIFT_CUT_SHORT_BEFORE_THE_RELOAD,
};

const IMAGE: &str = "postgres:18-alpine";

async fn docker_or_skip() -> Option<Docker> {
    let docker = Docker::connect_with_local_defaults().ok()?;
    if docker.ping().await.is_err() {
        eprintln!("Docker unavailable, skipping");
        return None;
    }
    // Docker is up: an image that cannot be pulled is a setup failure, not
    // a reason to pass without running anything.
    let mut pull = docker.create_image(
        Some(CreateImageOptionsBuilder::new().from_image(IMAGE).build()),
        None,
        None,
    );
    while let Some(item) = pull.next().await {
        if let Err(error) = item {
            panic!("Docker is available but {IMAGE} could not be pulled: {error}");
        }
    }
    Some(docker)
}

/// `script` in `container` as `user`: its exit code and its output.
async fn exec(docker: &Docker, container: &str, user: &str, script: &str) -> (i64, String) {
    let created = docker
        .create_exec(
            container,
            CreateExecOptions {
                cmd: Some(vec!["sh", "-c", script]),
                user: Some(user),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("create exec");
    let mut text = String::new();
    if let StartExecResults::Attached { mut output, .. } = docker
        .start_exec(&created.id, None)
        .await
        .expect("start exec")
    {
        while let Some(Ok(chunk)) = output.next().await {
            text.push_str(&chunk.to_string());
        }
    }
    let code = docker
        .inspect_exec(&created.id)
        .await
        .expect("inspect exec")
        .exit_code
        .unwrap_or(-1);
    (code, text)
}

/// A started PostgreSQL with an app role that is a superuser, as a
/// cluster's app user is, and a table to write to.
async fn postgres(docker: &Docker) -> String {
    let name = format!(
        "temps-test-fence-{}-{:08x}",
        std::process::id(),
        rand::random::<u32>()
    );
    docker
        .create_container(
            Some(CreateContainerOptionsBuilder::new().name(&name).build()),
            ContainerCreateBody {
                image: Some(IMAGE.to_string()),
                env: Some(vec!["POSTGRES_HOST_AUTH_METHOD=trust".to_string()]),
                ..Default::default()
            },
        )
        .await
        .expect("create container");
    docker
        .start_container(
            &name,
            None::<bollard::query_parameters::StartContainerOptions>,
        )
        .await
        .expect("start container");
    // The image's entrypoint runs a socket-only server while it initialises,
    // then the real one: wait until that answers over TCP.
    let mut ready = false;
    for _ in 0..120 {
        let (code, _) = exec(
            docker,
            &name,
            "postgres",
            "pg_isready -q -h 127.0.0.1 && psql -X -At -d postgres -c 'SELECT 1' >/dev/null 2>&1",
        )
        .await;
        if code == 0 {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(ready, "PostgreSQL in {name} never became ready");
    let (code, out) = exec(
        docker,
        &name,
        "postgres",
        "psql -X -v ON_ERROR_STOP=1 -d postgres \
         -c 'CREATE ROLE appuser LOGIN SUPERUSER' -c 'CREATE TABLE writes (x int)'",
    )
    .await;
    assert_eq!(code, 0, "{out}");
    name
}

async fn remove(docker: &Docker, name: &str) {
    let _ = docker
        .remove_container(
            name,
            Some(
                RemoveContainerOptionsBuilder::new()
                    .force(true)
                    .v(true)
                    .build(),
            ),
        )
        .await;
}

/// Start, in the background, an app session named `application_name` that
/// writes a row in a transaction it keeps open, and wait until it has.
async fn open_writer(docker: &Docker, name: &str, application_name: &str) -> i64 {
    let (code, out) = exec(
        docker,
        name,
        "postgres",
        &format!(
            "(printf 'BEGIN;\\nINSERT INTO writes VALUES (1);\\nSELECT pg_sleep(60);\\nCOMMIT;\\n' | \
              PGAPPNAME={application_name} psql -X -h 127.0.0.1 -U appuser -d postgres >/dev/null 2>&1 &)"
        ),
    )
    .await;
    assert_eq!(code, 0, "{out}");
    for _ in 0..100 {
        let (_, pid) = exec(
            docker,
            name,
            "postgres",
            &format!(
                "psql -X -At -d postgres -c \"SELECT pid FROM pg_stat_activity \
                 WHERE application_name = '{application_name}' AND state = 'active' \
                 AND query LIKE '%pg_sleep%'\""
            ),
        )
        .await;
        if let Ok(pid) = pid.trim().parse::<i64>() {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the writer '{application_name}' never started");
}

async fn session_alive(docker: &Docker, name: &str, pid: i64) -> bool {
    let (_, out) = exec(
        docker,
        name,
        "postgres",
        &format!(
            "psql -X -At -d postgres -c 'SELECT count(*) FROM pg_stat_activity WHERE pid = {pid}'"
        ),
    )
    .await;
    out.trim() == "1"
}

/// A client cannot escape the fence by calling itself `pg_autoctl…`: only
/// the keeper's own role with that name is spared, and the client's open
/// transaction is ended before the fence position is read.
#[tokio::test]
async fn a_client_named_like_the_keeper_is_still_ended_by_the_fence() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let writer = open_writer(&docker, &name, "pg_autoctl_writer").await;
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let report = parse_fence(&out).expect("a fence report");
        assert!(
            matches!(report, FenceReport::Fenced { sessions_ended, .. } if sessions_ended >= 1),
            "{report:?}"
        );
        assert!(
            !session_alive(&docker, &name, writer).await,
            "the session calling itself pg_autoctl survived the fence"
        );
        let (_, rows) = exec(
            &docker,
            &name,
            "postgres",
            "psql -X -At -d postgres -c 'SELECT count(*) FROM writes'",
        )
        .await;
        assert_eq!(rows.trim(), "0", "the ended transaction committed");
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// `pg_terminate_backend` only signals. A backend that has not exited
/// could still be finishing a commit after the position is read, so the
/// fence fails rather than report a position that may not cover it. Here
/// the backend is stopped (SIGSTOP), so it cannot exit.
#[tokio::test]
async fn the_fence_fails_while_an_ended_session_has_not_exited() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let writer = open_writer(&docker, &name, "app").await;
        let (code, out) = exec(&docker, &name, "postgres", &format!("kill -STOP {writer}")).await;
        assert_eq!(code, 0, "{out}");

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        let _ = exec(&docker, &name, "postgres", &format!("kill -CONT {writer}")).await;
        assert_ne!(code, 0, "the fence reported a position: {out}");
        assert!(parse_fence(&out).is_err(), "{out}");
        assert!(
            out.contains("had not exited") && out.contains(&writer.to_string()),
            "{out}"
        );
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// `default_transaction_read_only` is only a default: a session can turn it
/// off. The fence also rejects every new TCP login but pg_auto_failover's,
/// superusers included, so an app that reconnects and asks for a read-write
/// transaction still cannot write; lifting the fence lets it in again.
#[tokio::test]
async fn a_client_overriding_read_only_after_the_fence_cannot_write() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let write = |role: &str| {
            format!(
                "psql -X -v ON_ERROR_STOP=1 -h 127.0.0.1 -U {role} -d postgres \
                 -c 'SET default_transaction_read_only = off' \
                 -c 'BEGIN READ WRITE' -c 'INSERT INTO writes VALUES (1)' -c 'COMMIT'"
            )
        };
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        parse_fence(&out).expect("a fence report");

        for role in ["appuser", "postgres"] {
            let (code, out) = exec(&docker, &name, "postgres", &write(role)).await;
            assert_ne!(code, 0, "{role} wrote on the fenced member: {out}");
        }
        let (_, rows) = exec(
            &docker,
            &name,
            "postgres",
            "psql -X -At -d postgres -c 'SELECT count(*) FROM writes'",
        )
        .await;
        assert_eq!(rows.trim(), "0", "a write landed after the fence");

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &unfence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        parse_unfence(&out).expect("unfenced");
        let (code, out) = exec(&docker, &name, "postgres", &write("appuser")).await;
        assert_eq!(code, 0, "the lifted fence still blocks writes: {out}");
        let (_, hba) = exec(
            &docker,
            &name,
            "postgres",
            "grep -c temps-fence \"$(psql -X -At -d postgres -c 'SHOW hba_file')\" || true",
        )
        .await;
        assert_eq!(hba.trim(), "0", "the fence's rule was left in pg_hba.conf");
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn read_only(docker: &Docker, name: &str) -> String {
    let (_, out) = exec(
        docker,
        name,
        "postgres",
        "psql -X -At -d postgres -c 'SHOW default_transaction_read_only'",
    )
    .await;
    out.trim().to_string()
}

/// Temps lifts only a fence it recorded. A read-only mode an operator set
/// (here through `ALTER SYSTEM`, as Temps' own fence once looked) is left
/// alone by both the guard's restore and an unfence, and a fence laid over
/// it puts it back when lifted, rather than making the member writable.
#[tokio::test]
async fn a_read_only_mode_an_operator_set_is_left_alone() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            "psql -X -v ON_ERROR_STOP=1 -d postgres \
             -c 'ALTER SYSTEM SET default_transaction_read_only = on' -c 'SELECT pg_reload_conf()'",
        )
        .await;
        assert_eq!(code, 0, "{out}");
        for _ in 0..50 {
            if read_only(&docker, &name).await == "on" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(read_only(&docker, &name).await, "on");

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &restore_if_fenced_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(parse_restore(&out), Ok(RestoreOutcome::AlreadyWritable));
        assert_eq!(read_only(&docker, &name).await, "on", "restore lifted it");

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &unfence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(read_only(&docker, &name).await, "on", "unfence lifted it");

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        parse_fence(&out).expect("a fence report");
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &restore_if_fenced_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(parse_restore(&out), Ok(RestoreOutcome::Restored));
        assert_eq!(
            read_only(&docker, &name).await,
            "on",
            "lifting Temps' fence also lifted the operator's read-only mode"
        );
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// `pg_reload_conf()` only signals, and a server whose configuration has an
/// error keeps its old values. Lifting the fence then must not report the
/// member writable while new sessions are still read-only.
#[tokio::test]
async fn an_unfence_the_server_did_not_apply_is_not_reported_lifted() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let (code, out) = exec(&docker, &name, "postgres", &fence_script(FenceToken::default())).await;
        assert_eq!(code, 0, "{out}");
        parse_fence(&out).expect("a fence report");
        // An error in postgresql.conf: the server refuses the next reload.
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            "echo 'shared_buffers = = broken' >> \"$(psql -X -At -d postgres -c 'SHOW config_file')\"",
        )
        .await;
        assert_eq!(code, 0, "{out}");

        let (code, out) = exec(&docker, &name, "postgres", &unfence_script(FenceToken::default())).await;
        assert_ne!(code, 0, "the unfence reported success: {out}");
        assert!(parse_unfence(&out).is_err(), "{out}");
        assert_eq!(read_only(&docker, &name).await, "on");
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The write guard and a switchover's supervision can fence the same
/// member at the same moment. Each fence holds the member's lock and
/// replaces `pg_hba.conf` whole, so however many run at once the file ends
/// with one fence block, PostgreSQL parses it, and the fence still holds.
#[tokio::test]
async fn fences_applied_at_once_leave_one_valid_block() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let fences: Vec<_> = (0..8u64)
            .map(|i| {
                let script = fence_script(FenceToken {
                    process: 1,
                    issued: i,
                });
                let (docker, name) = (&docker, &name);
                async move { exec(docker, name, "postgres", &script).await }
            })
            .collect();
        for (code, out) in futures::future::join_all(fences).await {
            assert_eq!(code, 0, "{out}");
            parse_fence(&out).expect("a fence report");
        }
        let (_, blocks) = exec(
            &docker,
            &name,
            "postgres",
            "grep -c '^# temps-fence begin' \"$(psql -X -At -d postgres -c 'SHOW hba_file')\"",
        )
        .await;
        assert_eq!(blocks.trim(), "1", "fence blocks in pg_hba.conf");
        let (_, errors) = exec(
            &docker,
            &name,
            "postgres",
            "psql -X -At -d postgres -c 'SELECT count(*) FROM pg_hba_file_rules WHERE error IS NOT NULL'",
        )
        .await;
        assert_eq!(errors.trim(), "0", "pg_hba.conf no longer parses");
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            "psql -X -v ON_ERROR_STOP=1 -h 127.0.0.1 -U appuser -d postgres \
             -c 'SET default_transaction_read_only = off' -c 'INSERT INTO writes VALUES (1)'",
        )
        .await;
        assert_ne!(code, 0, "appuser wrote on the fenced member: {out}");

        // One unfence lifts it all, and the operator's own read-only mode
        // (none here) is what comes back.
        let last = FenceToken {
            process: 1,
            issued: 7,
        };
        let (code, out) = exec(&docker, &name, "postgres", &unfence_script(last)).await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(read_only(&docker, &name).await, "off");
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A restore the write guard decided before a switchover fenced the member,
/// or an unfence of an earlier switchover, can still run after it (its
/// caller stopped waiting, but the command ran in the container): it leaves
/// that newer fence alone. The order is by
/// switchover count within one Temps process, never by clock. A restore
/// decided after the fence lifts it, as it lifts a fence another Temps
/// process (before a restart) left.
#[tokio::test]
async fn a_restore_decided_before_a_fence_leaves_it_alone() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let token = |process, issued| FenceToken { process, issued };
    let result = std::panic::AssertUnwindSafe(async {
        let fence = |t| fence_script(t);
        let restore = |t| restore_if_fenced_script(t);
        let (code, out) = exec(&docker, &name, "postgres", &fence(token(7, 2))).await;
        assert_eq!(code, 0, "{out}");
        parse_fence(&out).expect("a fence report");

        let (code, out) = exec(&docker, &name, "postgres", &restore(token(7, 1))).await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(parse_restore(&out), Ok(RestoreOutcome::FencedSince));
        assert_eq!(
            read_only(&docker, &name).await,
            "on",
            "a stale restore lifted it"
        );
        // So does an unfence of the switchover before it, still running in
        // the member after its answer was lost.
        let (code, out) = exec(&docker, &name, "postgres", &unfence_script(token(7, 1))).await;
        assert_eq!(code, 0, "{out}");
        assert!(parse_unfence(&out).is_err(), "{out}");
        assert_eq!(
            read_only(&docker, &name).await,
            "on",
            "a stale unfence lifted it"
        );

        let (code, out) = exec(&docker, &name, "postgres", &restore(token(7, 2))).await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(parse_restore(&out), Ok(RestoreOutcome::Restored));
        assert_eq!(read_only(&docker, &name).await, "off");

        // A fence an earlier Temps process left, whatever its count.
        let (code, out) = exec(&docker, &name, "postgres", &fence(token(3, 40))).await;
        assert_eq!(code, 0, "{out}");
        let (code, out) = exec(&docker, &name, "postgres", &restore(token(7, 0))).await;
        assert_eq!(code, 0, "{out}");
        assert_eq!(parse_restore(&out), Ok(RestoreOutcome::Restored));
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A fence whose caller stopped waiting can still run after a later
/// switchover fenced the member. It keeps that switchover's token, so a late
/// lift of the earlier switchover still leaves the fence alone, and the
/// later switchover's own lift still opens it.
#[tokio::test]
async fn a_late_fence_keeps_the_newer_switchovers_token() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let token = |issued| FenceToken { process: 7, issued };
    let result = std::panic::AssertUnwindSafe(async {
        for t in [token(2), token(1)] {
            let (code, out) = exec(&docker, &name, "postgres", &fence_script(t)).await;
            assert_eq!(code, 0, "{out}");
            parse_fence(&out).expect("a fence report");
        }
        let (_, line) = exec(
            &docker,
            &name,
            "postgres",
            "grep '^# temps-fence begin' \"$(psql -X -At -d postgres -c 'SHOW hba_file')\"",
        )
        .await;
        assert!(
            line.contains(&format!("fenced-by={:016x}.2:", 7)),
            "the late fence replaced the newer token: {line}"
        );

        let (code, out) = exec(&docker, &name, "postgres", &unfence_script(token(1))).await;
        assert_eq!(code, 0, "{out}");
        assert!(parse_unfence(&out).is_err(), "{out}");
        assert_eq!(
            read_only(&docker, &name).await,
            "on",
            "a stale lift opened it"
        );

        let (code, out) = exec(&docker, &name, "postgres", &unfence_script(token(2))).await;
        assert_eq!(code, 0, "{out}");
        parse_unfence(&out).expect("lifted");
        assert_eq!(read_only(&docker, &name).await, "off");
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// An operator's read-only mode set in postgresql.conf, not through
/// `ALTER SYSTEM`: the fence records `unset` (no postgresql.auto.conf entry),
/// and its lift resets the entry and confirms the mode the file sets, `on`,
/// rather than waiting for `off` and failing with the fence's record left.
#[tokio::test]
async fn a_lift_confirms_the_read_only_mode_postgresql_conf_sets() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            "echo 'default_transaction_read_only = on' >> \"$(psql -X -At -d postgres -c 'SHOW config_file')\" \
             && psql -X -v ON_ERROR_STOP=1 -d postgres -c 'SELECT pg_reload_conf()'",
        )
        .await;
        assert_eq!(code, 0, "{out}");
        for _ in 0..50 {
            if read_only(&docker, &name).await == "on" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(read_only(&docker, &name).await, "on");

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &unfence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        parse_unfence(&out).expect("lifted");
        assert_eq!(read_only(&docker, &name).await, "on");
        let (_, blocks) = exec(
            &docker,
            &name,
            "postgres",
            "grep -c '^# temps-fence begin' \"$(psql -X -At -d postgres -c 'SHOW hba_file')\"",
        )
        .await;
        assert_eq!(blocks.trim(), "0", "the fence's record was left");
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A lift cut short (its command killed between removing the fence's rule
/// and reloading) leaves the server still enforcing the fence. The fence's
/// record is still there, so the next lift finds it and finishes: the app
/// can log in and write again, and nothing of the fence is left.
#[tokio::test]
async fn a_lift_cut_short_is_finished_by_the_next() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let write = "psql -X -v ON_ERROR_STOP=1 -h 127.0.0.1 -U appuser -d postgres \
                     -c 'INSERT INTO writes VALUES (1)'";
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        parse_fence(&out).expect("a fence report");

        let (code, out) = exec(&docker, &name, "postgres", LIFT_CUT_SHORT_BEFORE_THE_RELOAD).await;
        assert_eq!(code, 9, "{out}");
        let (code, _) = exec(&docker, &name, "postgres", write).await;
        assert_ne!(
            code, 0,
            "the server still enforces the fence until it reloads"
        );

        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &unfence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        parse_unfence(&out).expect("unfenced");
        let (code, out) = exec(&docker, &name, "postgres", write).await;
        assert_eq!(
            code, 0,
            "the second lift did not let the app back in: {out}"
        );
        assert_eq!(read_only(&docker, &name).await, "off");
        let (_, hba) = exec(
            &docker,
            &name,
            "postgres",
            "grep -c temps-fence \"$(psql -X -At -d postgres -c 'SHOW hba_file')\" || true",
        )
        .await;
        assert_eq!(
            hba.trim(),
            "0",
            "the fence's record was left in pg_hba.conf"
        );
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The member's own `ALTER SYSTEM` read-only mode, hidden from Temps'
/// session by a per-role setting, is still what a lift puts back: the fence
/// records the file's entry, not what its session sees.
#[tokio::test]
async fn a_lift_puts_back_the_files_read_only_mode_a_role_setting_hides() {
    let Some(docker) = docker_or_skip().await else {
        return;
    };
    let name = postgres(&docker).await;
    let result = std::panic::AssertUnwindSafe(async {
        let file_value = "psql -X -At -d postgres -c \"SELECT setting FROM pg_file_settings \
                          WHERE name = 'default_transaction_read_only' \
                          AND sourcefile LIKE '%postgresql.auto.conf'\"";
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            "psql -X -v ON_ERROR_STOP=1 -d postgres \
             -c 'ALTER SYSTEM SET default_transaction_read_only = on' \
             -c 'ALTER ROLE postgres SET default_transaction_read_only = off' \
             -c 'SELECT pg_reload_conf()'",
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &fence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let (code, out) = exec(
            &docker,
            &name,
            "postgres",
            &unfence_script(FenceToken::default()),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let (_, value) = exec(&docker, &name, "postgres", file_value).await;
        assert_eq!(
            value.trim(),
            "on",
            "the lift reset the member's own setting"
        );
    })
    .catch_unwind()
    .await;
    remove(&docker, &name).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
