// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The secret Temps shares with one deployment of a service, so a plugin
//! that runs as that deployment can tell Temps from anything else that
//! reaches its port.
//!
//! The deploy pipeline gives the secret to the deployment's containers as
//! [`PLUGIN_SECRET_ENV`]; the plugin host computes it again when it attaches
//! to that deployment. It is derived from this instance's encryption key and
//! the deployment's id, so nothing is stored, and no other deployment can
//! compute it: a new build of a plugin's service, which waits for an
//! administrator's approval, does not hold the secret of the approved build
//! that still runs next to it.

use crate::EncryptionService;

/// The environment variable a deployment's containers receive the secret in.
pub const PLUGIN_SECRET_ENV: &str = "TEMPS_PLUGIN_SECRET";

/// The secret of deployment `deployment_id`, as lowercase hex.
pub fn plugin_service_secret(encryption: &EncryptionService, deployment_id: i32) -> String {
    hex::encode(encryption.derive_subkey(&format!(
        "temps-plugin-service-auth-v2:deployment:{deployment_id}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_deployment_has_a_secret_of_its_own_that_only_this_instance_derives() {
        let instance = EncryptionService::new(&"7a".repeat(32)).expect("a key");
        let approved = plugin_service_secret(&instance, 41);
        assert_eq!(approved.len(), 64);
        assert!(approved.bytes().all(|byte| byte.is_ascii_hexdigit()));
        // The same deployment always gets the same secret: nothing is stored.
        assert_eq!(approved, plugin_service_secret(&instance, 41));
        // The next deployment of the same service gets another one.
        assert_ne!(approved, plugin_service_secret(&instance, 42));
        // Another instance's key gives unrelated secrets.
        let other = EncryptionService::new(&"3c".repeat(32)).expect("a key");
        assert_ne!(approved, plugin_service_secret(&other, 41));
    }
}
