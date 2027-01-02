// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What crosses from the control plane to a node, and from a node into a
//! workload.
//!
//! - [`DriveSpec`] is what a node needs to mount a drive: where the objects
//!   are and the credential that reaches them. It is the only type here that
//!   carries a secret, and it is never handed to a workload.
//! - [`DriveAttachment`] is what a workload gets: a drive id, a path and
//!   whether it may write. The runtime turns it into a bind of the node's
//!   mount, so the workload never sees the bucket or a key.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::DriveError;

/// Where workloads see a drive unless the attachment says otherwise.
pub const DEFAULT_MOUNT_ROOT: &str = "/mnt/drives";

/// Paths of a sandbox a drive may not cover: the work directory, the home
/// volume and the runtime's own directories.
const SANDBOX_RESERVED_PATHS: &[&str] = &[
    "/workspace",
    "/home/temps",
    "/run/temps-runtime",
    "/run/temps-pty",
    "/run/temps-source-import",
];

/// The objects of one drive and the credential that reaches them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DriveSource {
    /// `None` is AWS S3; anything else is an S3-compatible endpoint URL.
    pub endpoint: Option<String>,
    pub region: String,
    pub bucket: String,
    /// Key prefix inside the bucket, without a leading or trailing `/`.
    pub prefix: String,
    pub force_path_style: bool,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl fmt::Debug for DriveSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriveSource")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("force_path_style", &self.force_path_style)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// One drive a node must have mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DriveSpec {
    pub drive_id: i64,
    pub name: String,
    pub source: DriveSource,
}

/// One drive mounted into one workload: the shape every runtime takes.
pub use temps_workload::DriveMount as DriveAttachment;

/// What a node reports for one drive after a sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DriveMountStatus {
    pub drive_id: i64,
    pub name: String,
    pub mounted: bool,
    /// Why it is not mounted, when it should be.
    pub error: Option<String>,
}

/// What a node says after it was told which drives to hold.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DriveSyncReport {
    /// One status per drive asked for.
    pub drives: Vec<DriveMountStatus>,
    /// Drives the node should no longer hold and could not let go of yet.
    /// Their mounters still run with the credential, so the node is asked
    /// again until this is empty.
    #[serde(default)]
    pub unreleased: Vec<i64>,
}

impl DriveSyncReport {
    /// None of `drives` is mounted, each for the same `reason`.
    pub fn none_mounted(drives: &[DriveSpec], reason: &str) -> Self {
        Self {
            drives: drives
                .iter()
                .map(|drive| DriveMountStatus {
                    drive_id: drive.drive_id,
                    name: drive.name.clone(),
                    mounted: false,
                    error: Some(reason.to_string()),
                })
                .collect(),
            unreleased: Vec::new(),
        }
    }
}

/// Whether a node can mount drives at all, and what is missing when it
/// cannot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DriveHostCapability {
    pub available: bool,
    pub reason: Option<String>,
    /// The command that fixes `reason`, when one does.
    pub setup_command: Option<String>,
    pub mounter_version: Option<String>,
}

impl DriveHostCapability {
    pub fn unavailable(reason: impl Into<String>, setup_command: Option<&str>) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
            setup_command: setup_command.map(str::to_string),
            mounter_version: None,
        }
    }
}

/// Drive names become directory names and object key segments.
pub fn validate_drive_name(name: &str) -> Result<(), DriveError> {
    // A drive is addressed by name at `/drives/{name}`, where this one is
    // another endpoint.
    if name == "capability" {
        return Err(DriveError::InvalidName {
            name: name.to_string(),
        });
    }
    temps_workload_volumes::validate_name(name).map_err(|_| DriveError::InvalidName {
        name: name.to_string(),
    })
}

/// The path a drive is mounted at when the attachment names none.
pub fn default_mount_path(name: &str) -> String {
    format!("{DEFAULT_MOUNT_ROOT}/{name}")
}

/// Checks one attachment path and returns it normalized (no trailing `/`).
pub fn validate_mount_path(path: &str) -> Result<String, DriveError> {
    let invalid = |reason: String| DriveError::InvalidMountPath {
        path: path.to_string(),
        reason,
    };
    let normalized = temps_workload_volumes::normalize_mount_path(path).map_err(invalid)?;
    let overlaps = |reserved: &str| {
        normalized == reserved
            || normalized.starts_with(&format!("{reserved}/"))
            || reserved.starts_with(&format!("{normalized}/"))
    };
    if let Some(reserved) = SANDBOX_RESERVED_PATHS.iter().find(|r| overlaps(r)) {
        return Err(invalid(format!(
            "it overlaps '{reserved}', which the sandbox itself provides"
        )));
    }
    Ok(normalized)
}

/// Checks a workload's whole set of attachments: every path valid, no path
/// used twice, no path inside another, no drive attached twice.
pub fn validate_attachments(attachments: &[DriveAttachment]) -> Result<(), DriveError> {
    let mut paths: Vec<&str> = Vec::with_capacity(attachments.len());
    let mut drives = std::collections::BTreeSet::new();
    for attachment in attachments {
        let normalized = validate_mount_path(&attachment.mount_path)?;
        if normalized != attachment.mount_path {
            return Err(DriveError::InvalidMountPath {
                path: attachment.mount_path.clone(),
                reason: format!("it is not normalized; use '{normalized}'"),
            });
        }
        if !drives.insert(attachment.drive_id) {
            return Err(DriveError::DuplicateDrive {
                name: attachment.name.clone(),
            });
        }
        for other in &paths {
            let nested = attachment.mount_path == *other
                || attachment.mount_path.starts_with(&format!("{other}/"))
                || other.starts_with(&format!("{}/", attachment.mount_path));
            if nested {
                return Err(DriveError::OverlappingMountPaths {
                    first: (*other).to_string(),
                    second: attachment.mount_path.clone(),
                });
            }
        }
        paths.push(&attachment.mount_path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(drive_id: i64, path: &str) -> DriveAttachment {
        DriveAttachment {
            drive_id,
            name: format!("d{drive_id}"),
            mount_path: path.to_string(),
            read_only: false,
        }
    }

    #[test]
    fn the_credential_never_reaches_debug_output() {
        let source = DriveSource {
            endpoint: Some("https://s3.example.test".into()),
            region: "us-east-1".into(),
            bucket: "b".into(),
            prefix: "drives/x".into(),
            force_path_style: true,
            access_key_id: "AKIDSECRETISH".into(),
            secret_access_key: "very-secret".into(),
            session_token: Some("token-value".into()),
        };
        let printed = format!("{source:?}");
        assert!(!printed.contains("AKIDSECRETISH"), "{printed}");
        assert!(!printed.contains("very-secret"), "{printed}");
        assert!(!printed.contains("token-value"), "{printed}");
        assert!(printed.contains("drives/x"), "{printed}");
    }

    #[test]
    fn a_default_path_is_under_the_drive_root_and_valid() {
        let path = default_mount_path("datasets");
        assert_eq!(path, "/mnt/drives/datasets");
        assert_eq!(validate_mount_path(&path).unwrap(), path);
    }

    #[test]
    fn a_path_must_be_absolute_plain_and_outside_what_the_sandbox_provides() {
        for (path, needle) in [
            ("relative/path", "absolute"),
            ("/mnt/../etc", "'.' or '..'"),
            ("/mnt/a:b", "':'"),
            ("/", "overlaps '/'"),
            ("/proc/x", "overlaps '/proc'"),
            ("/run", "overlaps '/run/secrets'"),
            ("/workspace", "overlaps '/workspace'"),
            ("/workspace/data", "overlaps '/workspace'"),
            ("/home", "overlaps '/home/temps'"),
        ] {
            let error = validate_mount_path(path).unwrap_err().to_string();
            assert!(error.contains(needle), "{path}: {error}");
            assert!(error.contains(path), "{path}: {error}");
        }
    }

    #[test]
    fn repeated_slashes_do_not_hide_a_path() {
        for hidden in ["//workspace/data", "/run//temps-runtime", "//run/secrets"] {
            assert!(
                matches!(
                    validate_mount_path(hidden),
                    Err(DriveError::InvalidMountPath { path, .. }) if path == hidden
                ),
                "{hidden}"
            );
        }
        assert_eq!(validate_mount_path("//data//in/").unwrap(), "/data/in");
    }

    #[test]
    fn a_trailing_slash_is_dropped() {
        assert_eq!(validate_mount_path("/data/").unwrap(), "/data");
    }

    #[test]
    fn attachments_may_not_share_nest_or_repeat() {
        assert!(validate_attachments(&[attachment(1, "/a"), attachment(2, "/b")]).is_ok());

        let same = validate_attachments(&[attachment(1, "/a"), attachment(2, "/a")]).unwrap_err();
        assert!(
            matches!(same, DriveError::OverlappingMountPaths { .. }),
            "{same}"
        );

        let nested =
            validate_attachments(&[attachment(1, "/a"), attachment(2, "/a/b")]).unwrap_err();
        assert!(nested.to_string().contains("/a/b"), "{nested}");

        let twice = validate_attachments(&[attachment(1, "/a"), attachment(1, "/b")]).unwrap_err();
        assert!(
            matches!(twice, DriveError::DuplicateDrive { .. }),
            "{twice}"
        );
    }

    #[test]
    fn names_follow_the_volume_rules() {
        assert!(validate_drive_name("team-data").is_ok());
        for bad in ["", "a", "Has-Upper", "with space", "../x"] {
            let error = validate_drive_name(bad).unwrap_err().to_string();
            assert!(error.contains(bad), "{error}");
        }
    }
}
