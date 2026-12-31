// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A read-only root filesystem, a project's opt-in.
//!
//! The container then cannot change its own files: only the folders named
//! here and [`ReadOnlyRoot::ALWAYS_WRITABLE`] can be written, next to the
//! volumes the workload mounts. Each of them is an in-memory folder that
//! starts empty and is gone when the container stops.

use serde::{Deserialize, Serialize};

/// Folders no project may name: the root itself, what the kernel provides,
/// and the secret files Temps mounts.
const RESERVED: [&str; 4] = ["/proc", "/sys", "/dev", "/run/secrets"];

/// The writable folders beside [`ReadOnlyRoot::ALWAYS_WRITABLE`], checked,
/// sorted and without duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct ReadOnlyRoot(Vec<String>);

impl ReadOnlyRoot {
    /// Writable without naming it: most programs need a temporary folder.
    pub const ALWAYS_WRITABLE: &'static str = "/tmp";
    /// How many folders one project may name.
    pub const MAX_PATHS: usize = 32;
    /// How long one of them may be.
    pub const MAX_PATH_LEN: usize = 255;

    /// Check the folders a person or client named.
    pub fn parse<S: AsRef<str>>(paths: &[S]) -> Result<Self, WritablePathError> {
        let mut checked = paths
            .iter()
            .map(|path| check(path.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        checked.retain(|path| path != Self::ALWAYS_WRITABLE);
        checked.sort();
        checked.dedup();
        if checked.len() > Self::MAX_PATHS {
            return Err(WritablePathError::TooMany {
                count: checked.len(),
            });
        }
        Ok(Self(checked))
    }

    /// Read stored folders. One this build refuses is left out, so it stays
    /// read-only.
    pub fn from_stored<S: AsRef<str>>(paths: &[S]) -> Self {
        let kept: Vec<String> = paths
            .iter()
            .filter_map(|path| check(path.as_ref()).ok())
            .take(Self::MAX_PATHS)
            .collect();
        Self::parse(&kept).unwrap_or_default()
    }

    /// The folders the project named.
    pub fn paths(&self) -> &[String] {
        &self.0
    }

    /// Every folder to make writable.
    pub fn writable(&self) -> impl Iterator<Item = &str> {
        std::iter::once(Self::ALWAYS_WRITABLE).chain(self.0.iter().map(String::as_str))
    }
}

impl TryFrom<Vec<String>> for ReadOnlyRoot {
    type Error = WritablePathError;

    fn try_from(paths: Vec<String>) -> Result<Self, Self::Error> {
        Self::parse(&paths)
    }
}

impl From<ReadOnlyRoot> for Vec<String> {
    fn from(root: ReadOnlyRoot) -> Self {
        root.0
    }
}

/// `path` as it is stored: absolute, without a trailing slash.
fn check(path: &str) -> Result<String, WritablePathError> {
    let shown = || path.chars().take(80).collect::<String>();
    if path.len() > ReadOnlyRoot::MAX_PATH_LEN {
        return Err(WritablePathError::TooLong { path: shown() });
    }
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let mut parts = trimmed.split('/');
    // The first part is what stands before the leading slash.
    let absolute = parts.next() == Some("") && !trimmed.is_empty();
    if !absolute
        || path.chars().any(char::is_control)
        || parts.any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(WritablePathError::Invalid { path: shown() });
    }
    if RESERVED
        .iter()
        .any(|reserved| trimmed == *reserved || trimmed.starts_with(&format!("{reserved}/")))
    {
        return Err(WritablePathError::Reserved { path: shown() });
    }
    Ok(trimmed.to_string())
}

/// Why a writable folder was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WritablePathError {
    #[error("'{path}' is not a folder inside the container: name it with its full path, such as /var/cache/nginx, without '.', '..' or '//'")]
    Invalid { path: String },
    #[error("'{path}...' is longer than {max} characters", max = ReadOnlyRoot::MAX_PATH_LEN)]
    TooLong { path: String },
    #[error("'{path}' cannot be made writable: /proc, /sys, /dev and /run/secrets are managed by the server")]
    Reserved { path: String },
    #[error("{count} writable folders are named; the limit is {max}", max = ReadOnlyRoot::MAX_PATHS)]
    TooMany { count: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_sorted_without_duplicates_and_tmp_is_always_there() {
        let root = ReadOnlyRoot::parse(&["/var/run", "/app/cache/", "/app/cache", "/tmp"])
            .expect("valid folders");
        assert_eq!(root.paths(), ["/app/cache", "/var/run"]);
        assert_eq!(
            root.writable().collect::<Vec<_>>(),
            ["/tmp", "/app/cache", "/var/run"]
        );
        // A folder below /run is fine: only the secrets are reserved.
        assert!(ReadOnlyRoot::parse(&["/run", "/run/secretsfoo", "/devices"]).is_ok());
    }

    #[test]
    fn a_folder_that_is_not_one_is_refused() {
        for path in [
            "",
            "/",
            "//",
            "app",
            "./app",
            "/app/../etc",
            "/app//x",
            "/./app",
            "/a\0b",
            "/a\nb",
        ] {
            assert!(
                matches!(
                    ReadOnlyRoot::parse(&[path]),
                    Err(WritablePathError::Invalid { .. })
                ),
                "{path:?}"
            );
        }
        for path in [
            "/proc",
            "/proc/",
            "/sys/fs",
            "/dev/shm",
            "/run/secrets",
            "/run/secrets/a",
        ] {
            assert!(
                matches!(
                    ReadOnlyRoot::parse(&[path]),
                    Err(WritablePathError::Reserved { .. })
                ),
                "{path:?}"
            );
        }
        assert!(matches!(
            ReadOnlyRoot::parse(&[format!("/{}", "é".repeat(200))]),
            Err(WritablePathError::TooLong { .. })
        ));
        let many: Vec<String> = (0..33).map(|n| format!("/d{n}")).collect();
        assert_eq!(
            ReadOnlyRoot::parse(&many),
            Err(WritablePathError::TooMany { count: 33 })
        );
    }

    #[test]
    fn a_stored_folder_this_build_refuses_stays_read_only() {
        let root = ReadOnlyRoot::from_stored(&["/proc", "/data", "x"]);
        assert_eq!(root.paths(), ["/data"]);
    }

    #[test]
    fn the_wire_form_is_the_list_and_is_checked() {
        let root = ReadOnlyRoot::parse(&["/data"]).expect("valid");
        assert_eq!(serde_json::to_string(&root).expect("json"), r#"["/data"]"#);
        assert!(serde_json::from_str::<ReadOnlyRoot>(r#"["/proc"]"#).is_err());
    }
}
