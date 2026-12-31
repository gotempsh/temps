// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What this `temps serve` process reports about where it runs, for the
//! topology status (ADR-134).

use temps_config::{SecretSource, ServerConfig};
use temps_core::topology::{ControlPlaneProcess, DatabaseAddress, KeyMaterialSource};
use tracing::warn;

use super::ServeRole;

/// The facts only the serve bootstrap knows: the role decides whether this
/// process holds the public listeners, and the configuration says where the
/// installation key and the database are.
///
/// A fact that cannot be established is left out, so the status reports it
/// as unknown; nothing here can stop the server from starting.
pub(super) fn control_plane_process(role: ServeRole, config: &ServerConfig) -> ControlPlaneProcess {
    let key_material = match temps_config::installation_key_source(&config.data_dir) {
        Ok(source) => source.as_ref().map(key_material_source),
        Err(error) => {
            warn!(
                error = %error,
                "Could not tell where the installation key is read from; the topology status reports it as unknown"
            );
            None
        }
    };
    ControlPlaneProcess {
        serves_public_traffic: role == ServeRole::All,
        key_material,
        database: DatabaseAddress::from_database_url(&config.database_url),
        hostname: Some(gethostname::gethostname().to_string_lossy().into_owned())
            .filter(|hostname| !hostname.is_empty()),
    }
}

/// Every address the console listens on, as configured.
pub(super) fn console_listener_addresses(config: &ServerConfig) -> Vec<&str> {
    std::iter::once(config.console_address.as_str())
        .chain(config.public_surface_address())
        .chain(
            config
                .console_admin_address
                .as_deref()
                .filter(|address| !address.is_empty()),
        )
        .collect()
}

fn key_material_source(source: &SecretSource) -> KeyMaterialSource {
    match source {
        SecretSource::Environment { .. } => KeyMaterialSource::Environment,
        SecretSource::InjectedFile { .. } => KeyMaterialSource::InjectedFile,
        SecretSource::DataDir { .. } => KeyMaterialSource::DataDirectory,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn every_key_source_maps_to_where_the_key_is_read() {
        assert_eq!(
            key_material_source(&SecretSource::Environment {
                variable: temps_config::ENCRYPTION_KEY_ENV
            }),
            KeyMaterialSource::Environment
        );
        assert_eq!(
            key_material_source(&SecretSource::InjectedFile {
                variable: temps_config::ENCRYPTION_KEY_FILE_ENV,
                path: PathBuf::from("/run/secrets/encryption-key"),
            }),
            KeyMaterialSource::InjectedFile
        );
        assert_eq!(
            key_material_source(&SecretSource::DataDir {
                path: PathBuf::from("/var/lib/temps/encryption_key"),
            }),
            KeyMaterialSource::DataDirectory
        );
    }
}
