// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

mod login_service;
mod settings_copy;
#[cfg(test)]
mod tests;
mod watch;

pub use login_service::{
    NewRegistryLogin, RegistryCredentials, RegistryLogin, RegistryLoginChange, RegistryLoginService,
};
pub use watch::{RegistryLoginWatch, EXPIRY_NOTICE_DAYS};
