// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! temps-image-automation: pull-based image deployments (ADR-140).
//!
//! An environment can follow an image in a registry. Temps scans the
//! registry on an interval, chooses a tag with the source's policy, resolves
//! it to a digest and, when that digest is new, queues a deployment pinned to
//! it. A CI pipeline then needs push access to its registry and nothing else:
//! no credential that can deploy leaves the instance.

pub mod access;
pub mod audit;
pub mod error;
pub mod handlers;
mod host_limits;
pub mod image_ref;
pub mod plugin;
pub mod policy;
pub mod reconciler;
pub mod registry;
pub mod services;
#[cfg(test)]
mod test_support;

pub use access::{InstanceRegistryAccess, RegistryAccessSource};
pub use error::ImageAutomationError;
pub use image_ref::{ImageRefError, ImageRepository};
pub use plugin::ImageAutomationPlugin;
pub use policy::{Policy, PolicyError, PolicyKind};
pub use reconciler::{ImageReconciler, ScanOutcome};
pub use registry::{
    HttpImageRegistry, ImageRegistry, RegistryAccess, RegistryCredentials, RegistryError,
    ResolvedImage,
};
pub use services::{
    DeploymentTarget, ImageSourceConfig, ImageSourceService, SavedImageSource, SourceDeployment,
    SourceHistory,
};
