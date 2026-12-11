// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Temps CLI - Single entrypoint for all services
//!
//! This binary delegates to `temps_cli::run` (defined in `lib.rs`) so the
//! same dispatch can be reused by EE-bundled binaries that need to
//! register additional plugins. See ADR 0001 §"Extension points exposed
//! by OSS".

#![allow(
    clippy::disallowed_methods,
    reason = "temps-cli is the bootstrap binary: it parses process arguments and bootstrap environment (database URL, data dir, listen addresses) before any database exists, and may use anyhow::Context (CLAUDE.md)"
)]
// jemalloc fragments far less than system malloc under the proxy's workload
// and its dirty-page decay returns freed memory to the OS (system allocators
// ratchet at the high-water mark). Not available on MSVC.
//
// On glibc Linux it is also `malloc` for the C code linked into the binary
// (the `override_allocator_on_supported_platforms` feature in Cargo.toml).
// OpenSSL allocates tens of kilobytes per TLS connection through `malloc`;
// served by glibc, that memory stayed in one arena per thread after the
// connections closed (about 40 MB after 1,000 TLS keep-alive connections).
//
// Heap profiling: set
//   MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:/tmp/jeprof
// (inert / zero overhead when unset). Where jemalloc does not replace
// `malloc` (musl, macOS) the variable is `_RJEM_MALLOC_CONF`.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's defaults are tuned for one large process per machine; Temps
/// shares a small one (2 GB) with its database and the user's workloads.
/// Measured on an instance serving three projects, these settings hold about
/// 20 MB less when idle and 40 MB less after traffic:
/// - `narenas:1`: jemalloc defaults to four arenas per CPU, each keeping its
///   own free pages; Temps' allocations come from a handful of threads. With
///   100 projects and saturating proxy load, one arena held 10 MB less than
///   four on 2 CPUs and 11 MB less on 8, at the same requests per second and
///   CPU per request (within run-to-run noise on both).
/// - `background_thread`, `dirty_decay_ms:1000`, `muzzy_decay_ms:0`: return
///   freed pages to the OS within a second, from a background thread, instead
///   of waiting for a later allocation to trigger it.
/// - `tcache_max`: the largest block a thread keeps in its own cache, 4 KiB
///   where jemalloc serves Rust code only. Where it is also `malloc` (glibc
///   Linux) the limit is 32 KiB: OpenSSL takes a buffer of about 17 KB
///   whenever a connection has a TLS record to read or write and gives it
///   back when done, and above the limit each of those locks an arena.
///   Measured with 1,000 TLS keep-alive connections, 4 KiB cost about 5% of
///   the requests per second; 32 KiB holds about 2 MB more after the load.
///
/// The environment variable (`MALLOC_CONF`, see above) is applied after
/// these, so it can still override them (heap profiling). Linux only:
/// background threads are unsupported on macOS.
///
/// jemalloc looks this symbol up by name, and the name carries the `_rjem_`
/// prefix exactly where its `malloc` does: everywhere but glibc Linux.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[export_name = "malloc_conf"]
pub static MALLOC_CONF: &[u8; 87] =
    b"narenas:1,background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,tcache_max:32768\0";

/// The settings above where jemalloc serves Rust code only.
#[cfg(all(target_os = "linux", not(target_env = "gnu")))]
#[export_name = "_rjem_malloc_conf"]
pub static MALLOC_CONF: &[u8; 86] =
    b"narenas:1,background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,tcache_max:4096\0";

fn main() -> anyhow::Result<()> {
    temps_cli::run(Vec::new())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::ffi::{c_char, c_int, c_void, CStr};

    extern "C" {
        #[cfg_attr(target_env = "gnu", link_name = "mallctl")]
        #[cfg_attr(not(target_env = "gnu"), link_name = "_rjem_mallctl")]
        fn mallctl(
            name: *const c_char,
            old: *mut c_void,
            old_len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }

    fn option<T: Copy + Default>(name: &CStr) -> T {
        let mut value = T::default();
        let mut len = std::mem::size_of::<T>();
        // SAFETY: `value` is a `T` of `len` bytes, the size jemalloc writes for
        // the options read below; nothing is written.
        let status = unsafe {
            mallctl(
                name.as_ptr(),
                (&mut value as *mut T).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(status, 0, "mallctl {name:?}");
        value
    }

    /// Bytes this thread has allocated through jemalloc so far.
    #[cfg(target_env = "gnu")]
    fn allocated_by_this_thread() -> u64 {
        option::<u64>(c"thread.allocated")
    }

    /// Set on the copy of this test binary that checks the settings.
    const CLEAN_PROCESS: &str = "TEMPS_TEST_ALLOCATOR_DEFAULTS";
    const CHECK: &str = "tests::jemalloc_runs_with_the_compiled_in_settings";
    /// The variables jemalloc reads its options from, with and without the
    /// symbol prefix.
    const OVERRIDES: [&str; 2] = ["MALLOC_CONF", "_RJEM_MALLOC_CONF"];

    /// jemalloc reads its environment variable before `main`, so a
    /// developer's override (heap profiling) would change what this process
    /// reports. The check runs in a copy of the test binary started without
    /// it.
    #[test]
    fn the_compiled_in_allocator_settings_are_the_ones_jemalloc_runs_with() {
        let mut check = std::process::Command::new(std::env::current_exe().unwrap());
        check
            .args(["--exact", CHECK, "--nocapture", "--test-threads=1"])
            .env(CLEAN_PROCESS, "1");
        for variable in OVERRIDES {
            check.env_remove(variable);
        }
        let output = check.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Run by the test above, in a process without an override.
    #[test]
    fn jemalloc_runs_with_the_compiled_in_settings() {
        if std::env::var_os(CLEAN_PROCESS).is_none() {
            return;
        }
        assert_eq!(super::MALLOC_CONF.last(), Some(&0));
        assert_eq!(option::<u32>(c"opt.narenas"), 1);
        assert!(option::<bool>(c"opt.background_thread"));
        assert_eq!(option::<isize>(c"opt.dirty_decay_ms"), 1000);
        assert_eq!(option::<isize>(c"opt.muzzy_decay_ms"), 0);
        let tcache_max = if cfg!(target_env = "gnu") {
            32768
        } else {
            4096
        };
        assert_eq!(option::<usize>(c"opt.tcache_max"), tcache_max);
    }

    /// What C code allocates with `malloc` is served by jemalloc, not by
    /// glibc, whose per-thread arenas keep freed memory.
    #[cfg(target_env = "gnu")]
    #[test]
    fn malloc_called_from_c_is_served_by_jemalloc() {
        const SIZE: usize = 1 << 20;
        let before = allocated_by_this_thread();
        // `black_box`: an optimized build otherwise drops an allocation that
        // is only written to and freed, and there is nothing to count.
        // SAFETY: a plain allocation, written to and freed below.
        let block = std::hint::black_box(unsafe { libc::malloc(std::hint::black_box(SIZE)) });
        assert!(!block.is_null());
        // SAFETY: `block` is `SIZE` writable bytes.
        unsafe { std::ptr::write_bytes(block.cast::<u8>(), 1, SIZE) };
        let after = allocated_by_this_thread();
        // SAFETY: `block` came from `malloc` above and is not used again.
        unsafe { libc::free(block) };
        assert!(
            after - before >= SIZE as u64,
            "jemalloc counted {} bytes for a {SIZE}-byte malloc",
            after - before
        );
    }

    /// OpenSSL is the C code that allocates most: every TLS connection's
    /// state and buffers.
    #[cfg(target_env = "gnu")]
    #[test]
    fn openssl_allocates_through_jemalloc() {
        use pingora_openssl::ssl::{SslContext, SslMethod};

        let before = allocated_by_this_thread();
        let contexts: Vec<SslContext> = (0..4)
            .map(|_| SslContext::builder(SslMethod::tls()).unwrap().build())
            .collect();
        let after = allocated_by_this_thread();
        drop(contexts);
        assert!(
            after - before > 4 * 1024,
            "jemalloc counted {} bytes while OpenSSL built four TLS contexts",
            after - before
        );
    }
}
