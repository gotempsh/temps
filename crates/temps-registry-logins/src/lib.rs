// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Logins to container registries.
//!
//! - [`address`]: the one spelling registries are compared by;
//! - [`services`]: the stored logins, which of them pulls an image for a
//!   project, and the periodic check with its warnings;
//! - [`check`]: asking a registry whether a login works;
//! - [`handlers`]: `/registry-logins`, under a permission of its own.

pub mod address;
pub mod check;
pub mod error;
pub mod handlers;
pub mod plugin;
pub mod services;
mod source;
#[cfg(test)]
mod test_support;

pub use error::RegistryLoginError;
pub use plugin::RegistryLoginsPlugin;
pub use services::{RegistryCredentials, RegistryLoginService};
pub use source::{NoRegistryLogins, RegistryCredentialSource};
