// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A drive as a workload sees it: a directory at a path. What backs the
//! drive and the credential that reaches it stay with the node
//! (`temps-workload-drives`); nothing here could mount one.

use serde::{Deserialize, Serialize};

/// One drive mounted into one workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DriveMount {
    /// The drive, as the node that holds it knows it.
    pub drive_id: i64,
    /// The drive's name, for messages.
    pub name: String,
    /// Absolute path inside the workload.
    pub mount_path: String,
    /// The workload may read the drive but not change it.
    #[serde(default)]
    pub read_only: bool,
}
