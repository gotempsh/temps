// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Building a container under a staging name, so its real name only ever
//! names a finished container.
//!
//! A create with steps after Docker's `create` call (secrets uploaded into
//! the container, networks attached) can be cut short between them: a
//! cancelled future, a runtime shutting down, a crashed process. No cleanup
//! guard runs in every one of those cases, and a container left under the
//! instance's name would later be started without its secrets or networks.
//! Built under `<name>-creating-<suffix>` and renamed to `<name>` only once
//! every step succeeded, an interrupted create leaves nothing under the
//! name: recovery sees the instance missing and creates it again, without
//! ever having to decide whether a container found under the name is its
//! own.
//!
//! What such a create does leave is a never-started container under its
//! staging name. Nothing here removes it: neither its name nor its labels
//! prove it abandoned (another create of the same instance can be between
//! its create and its rename right now, and labels come from the caller),
//! and removing a live container is worse than leaving an unstarted one.

use std::sync::atomic::{AtomicU64, Ordering};

use bollard::query_parameters::RenameContainerOptions;
use bollard::Docker;

/// Separates the instance name from the staging suffix.
pub const STAGING_MARKER: &str = "-creating-";

/// A staging name for `name`, unique within this process and across
/// processes (the time and the process ID are part of it).
pub fn staging_name(name: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!(
        "{name}{STAGING_MARKER}{:x}{:08x}{:x}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The instance name a staging name stands for; `None` for any other name.
pub fn final_name_of(staged: &str) -> Option<&str> {
    staged
        .rsplit_once(STAGING_MARKER)
        .map(|(name, _)| name)
        .filter(|name| !name.is_empty())
}

/// Give the finished container `container_id` its real name. Fails (Docker
/// answers 409) when another container took the name meanwhile.
pub async fn rename_to_final(
    docker: &Docker,
    container_id: &str,
    name: &str,
) -> Result<(), bollard::errors::Error> {
    docker
        .rename_container(
            container_id,
            RenameContainerOptions {
                name: name.to_string(),
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staging_name_stands_for_its_instance() {
        let staged = staging_name("temps-job-3-a1");
        assert!(staged.starts_with("temps-job-3-a1-creating-"), "{staged}");
        assert_eq!(final_name_of(&staged), Some("temps-job-3-a1"));
        assert_ne!(staging_name("temps-job-3-a1"), staged, "unique");
        assert_eq!(final_name_of("temps-job-3-a1"), None);
    }
}
