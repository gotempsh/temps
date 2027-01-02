// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service layer for the standalone sandbox API. All business logic lives
//! here; HTTP handlers are thin wrappers that call into these services.

pub mod agent_run_bridge;
pub mod create_policy;
pub mod creation_progress;
pub mod drives;
pub mod egress_recording;
pub mod exec;
pub mod expiration_sweeper;
pub mod fs;
pub mod image_preparation;
pub mod job_tracker;
pub mod placement;
pub mod preview_access;
pub mod preview_password;
pub mod preview_urls;
pub mod public_id;
pub mod registry;
pub mod row_status;
pub mod sandbox_service;
pub mod service_manager;
pub mod snapshot_service;
pub mod worker_preview_relay;

pub use exec::{ExecOptions, ExecResult};
pub use expiration_sweeper::SandboxExpirationSweeper;
pub use job_tracker::{Job, JobLogEvent, JobState, JobStatus, JobTracker};
pub use preview_urls::PreviewUrlParts;
pub use registry::StandaloneSandboxRegistry;
pub use sandbox_service::{
    is_managed_application_workspace_image, managed_application_workspace_image,
    ApplicationWorkspaceConfig, ApplicationWorkspaceSandbox, ApplicationWorkspaceUsage,
    CreateSandboxRequest, LinkedService, SandboxService, SandboxSource, SandboxSummary,
    ScopedRuntime,
};
pub use snapshot_service::{SnapshotService, StorageSummary};
