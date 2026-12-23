// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Memory limit of the containers Temps runs its own work in (database dumps,
//! bucket mirrors, vulnerability scans).
//!
//! They share the host with the server and the user's workloads, so one that
//! misbehaves must end itself rather than push the host out of memory.

use bollard::models::HostConfig;

/// Memory of one helper. The tools stream, so this bounds a misbehaving run
/// rather than sizing a normal one, which stays far below it.
pub const HELPER_MEMORY_BYTES: i64 = 2 * 1024 * 1024 * 1024;

/// Exit code of a container whose command was killed (128 + SIGKILL), which is
/// how the kernel ends one that reached its memory limit.
pub const KILLED_EXIT_CODE: i64 = 137;

/// `host_config` limited to [`HELPER_MEMORY_BYTES`], swap included.
pub fn with_helper_memory_limit(host_config: HostConfig) -> HostConfig {
    HostConfig {
        memory: Some(HELPER_MEMORY_BYTES),
        memory_swap: Some(HELPER_MEMORY_BYTES),
        ..host_config
    }
}

/// What to add to the error of a helper that ended with `exit_code`, when that
/// code means it was killed.
pub fn killed_helper_hint(exit_code: i64) -> Option<String> {
    (exit_code == KILLED_EXIT_CODE).then(|| {
        format!(
            "the container was killed, most likely because it reached its {} MiB memory limit \
             or the host ran out of memory",
            HELPER_MEMORY_BYTES / (1024 * 1024)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_covers_swap_and_keeps_the_other_settings() {
        let limited = with_helper_memory_limit(HostConfig {
            auto_remove: Some(true),
            network_mode: Some("host".to_string()),
            ..Default::default()
        });

        assert_eq!(limited.memory, Some(HELPER_MEMORY_BYTES));
        assert_eq!(limited.memory_swap, Some(HELPER_MEMORY_BYTES));
        assert_eq!(limited.auto_remove, Some(true));
        assert_eq!(limited.network_mode.as_deref(), Some("host"));
    }

    #[test]
    fn only_a_killed_container_gets_the_hint() {
        assert!(killed_helper_hint(137).is_some_and(|hint| hint.contains("2048 MiB")));
        for code in [0, 1, 2, 143] {
            assert_eq!(killed_helper_hint(code), None, "{code}");
        }
    }
}
