// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A pooled connection gives back the buffers a large statement needed. In a
//! binary of its own, because it replaces the global allocator to count the
//! bytes the process holds.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use temps_test_containers::TestContainerExt;
use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

static HELD: AtomicIsize = AtomicIsize::new(0);

struct Counting;

// SAFETY: every call is passed to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HELD.fetch_add(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the caller upholds `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the caller upholds `dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const STATEMENT_BYTES: usize = 8 * 1024 * 1024;

#[tokio::test]
async fn an_idle_connection_does_not_keep_the_buffers_of_a_large_statement() -> anyhow::Result<()> {
    let container = match GenericImage::new("postgres", "18-alpine")
        .with_exposed_port(testcontainers::core::ContainerPort::Tcp(5432))
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Skipping Docker-dependent pool buffer test: {error}");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let host = container.get_host().await?.to_string();
    let port = container.get_host_port_ipv4(5432).await?;
    let db =
        temps_database::connect_pooled(&format!("postgresql://postgres@{host}:{port}/postgres"))
            .await?;
    // Both directions: the value is sent to the server and read back.
    let echo = async |value: String| -> anyhow::Result<usize> {
        let row = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT $1::text AS value",
                [value.into()],
            ))
            .await?
            .ok_or_else(|| anyhow::anyhow!("no row"))?;
        Ok(row.try_get::<String>("", "value")?.len())
    };
    // Every connection prepares the statement once before the baseline.
    for _ in 0..20 {
        echo("warm".to_string()).await?;
    }
    let before = HELD.load(Ordering::Relaxed);

    // The pool hands connections out in turn, so this reaches all of them.
    for _ in 0..20 {
        assert_eq!(echo("x".repeat(STATEMENT_BYTES)).await?, STATEMENT_BYTES);
    }

    // A connection is returned to the pool by a task of its own.
    let allowed = (STATEMENT_BYTES / 8) as isize;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut kept = isize::MAX;
    while Instant::now() < deadline {
        kept = HELD.load(Ordering::Relaxed) - before;
        if kept < allowed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        kept < allowed,
        "idle connections still hold {kept} bytes after statements of {STATEMENT_BYTES} bytes"
    );
    // The connections still work.
    assert_eq!(echo("after".to_string()).await?, 5);
    Ok(())
}
