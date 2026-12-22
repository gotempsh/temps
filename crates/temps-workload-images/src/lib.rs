// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which container images this server may run.
//!
//! An administrator sets the policy for the whole server and an environment
//! can add to it, never take away ([`ImagePolicyService`]). Everything that
//! starts a workload from an image asks one place whether it may:
//! [`ImageAdmissionService`]. It decides on the reference alone, so it can
//! answer before anything is pulled; a plugin that needs the image itself
//! hooks in later, where the image has been resolved on the host that runs it.
//!
//! With no policy stored nothing is restricted.
//!
//! The policy covers images a project brings. It does not cover the images
//! Temps runs for itself or for managed services: those are chosen by the
//! release, not by whoever deploys.

pub mod error;
pub mod handlers;
pub mod plugin;
pub mod services;

pub use error::{ImageAdmissionError, ImagePolicyError};
pub use plugin::WorkloadImagesPlugin;
pub use services::{
    ImageAdmissionService, ImagePolicyService, ImageRules, ImageRulesSource, RuleOrigin,
};
