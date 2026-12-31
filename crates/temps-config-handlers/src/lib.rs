// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod deployment_access_default;
pub mod encryption_key;
mod enrollment_audit;
mod handler;
pub mod onboarding;
pub mod outbound;
pub mod plugin;
pub mod plugin_rules;
pub mod private_ingress;
mod second_factor_rules;

pub use handler::{configure_routes, ConsoleSelfUpdater, SettingsApiDoc, SettingsState};
pub use plugin::ConfigPlugin;
