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
// ratchet at the high-water mark). Heap profiling: set
//   _RJEM_MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:19,prof_prefix:/tmp/jeprof
// (inert / zero overhead when unset). Not available on MSVC.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's defaults are tuned for one large process per machine; Temps
/// shares a small one (2 GB) with its database and the user's workloads.
/// Measured on an instance serving three projects, these settings hold about
/// 20 MB less when idle and 40 MB less after traffic:
/// - `narenas:4`: one arena per four CPUs by default, each keeping its own free
///   pages; Temps' allocations come from a handful of threads.
/// - `background_thread`, `dirty_decay_ms:1000`, `muzzy_decay_ms:0`: return
///   freed pages to the OS within a second, from a background thread, instead
///   of waiting for a later allocation to trigger it.
/// - `tcache_max:4096`: per-thread caches keep only small sizes.
///
/// `_RJEM_MALLOC_CONF` is applied after these, so it can still override them
/// (heap profiling above). Linux only: background threads are unsupported on
/// macOS.
#[cfg(target_os = "linux")]
#[export_name = "_rjem_malloc_conf"]
pub static MALLOC_CONF: &[u8; 86] =
    b"narenas:4,background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,tcache_max:4096\0";

fn main() -> anyhow::Result<()> {
    temps_cli::run(Vec::new())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::ffi::{c_char, c_int, c_void, CStr};

    extern "C" {
        #[link_name = "_rjem_mallctl"]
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

    /// Set on the copy of this test binary that checks the settings.
    const CLEAN_PROCESS: &str = "TEMPS_TEST_ALLOCATOR_DEFAULTS";
    const CHECK: &str = "tests::jemalloc_runs_with_the_compiled_in_settings";

    /// jemalloc reads `_RJEM_MALLOC_CONF` before `main`, so a developer's
    /// override (heap profiling) would change what this process reports.
    /// The check runs in a copy of the test binary started without it.
    #[test]
    fn the_compiled_in_allocator_settings_are_the_ones_jemalloc_runs_with() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHECK, "--nocapture", "--test-threads=1"])
            .env_remove("_RJEM_MALLOC_CONF")
            .env(CLEAN_PROCESS, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Run by the test above, in a process without `_RJEM_MALLOC_CONF`.
    #[test]
    fn jemalloc_runs_with_the_compiled_in_settings() {
        if std::env::var_os(CLEAN_PROCESS).is_none() {
            return;
        }
        assert_eq!(super::MALLOC_CONF.last(), Some(&0));
        assert_eq!(option::<u32>(c"opt.narenas"), 4);
        assert!(option::<bool>(c"opt.background_thread"));
        assert_eq!(option::<isize>(c"opt.dirty_decay_ms"), 1000);
        assert_eq!(option::<isize>(c"opt.muzzy_decay_ms"), 0);
        assert_eq!(option::<usize>(c"opt.tcache_max"), 4096);
    }
}
