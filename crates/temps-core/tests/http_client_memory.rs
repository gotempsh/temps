// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Clients built with `temps_core::http_client` share one copy of the trusted
//! roots. In a binary of its own, because it replaces the global allocator to
//! count the bytes the clients hold.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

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

const CLIENTS: usize = 20;

/// Bytes held by `CLIENTS` clients from `build`, kept alive together.
fn held_by(build: impl Fn() -> reqwest::Client) -> isize {
    let before = HELD.load(Ordering::Relaxed);
    let clients: Vec<_> = (0..CLIENTS).map(|_| build()).collect();
    let held = HELD.load(Ordering::Relaxed) - before;
    drop(clients);
    held
}

#[test]
fn clients_share_one_copy_of_the_trusted_roots() {
    // The shared configuration itself is built once, on first use.
    drop(temps_core::http_client::client());

    let shared = held_by(temps_core::http_client::client);
    let own = held_by(|| reqwest::Client::builder().build().unwrap());
    println!(
        "{CLIENTS} clients: {} KB with the shared configuration, {} KB with their own",
        shared / 1024,
        own / 1024
    );
    // Each client of its own copies every bundled root (and the system's);
    // a shared one holds only its connection pool and settings.
    assert!(
        shared * 3 < own,
        "shared: {shared} bytes, own: {own} bytes for {CLIENTS} clients"
    );
}
