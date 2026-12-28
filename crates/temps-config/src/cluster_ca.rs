// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Transactional per-cluster CA initialization shared by enrollment-token
//! minting and node registration.

use crate::{ClusterCaRotationResult, ConfigService};
use temps_core::EncryptionService;

/// A resolved cluster CA: the public certificate and decrypted private key.
pub struct ClusterCa {
    pub cert_pem: String,
    pub key_pem: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ClusterCaError {
    #[error(transparent)]
    Settings(#[from] crate::ConfigServiceError),
    #[error("Cluster CA generation failed: {0}")]
    Pki(String),
    #[error("Cluster CA encryption failed: {0}")]
    Encryption(String),
    /// A CA is stored, and its private key does not open with this server's
    /// keys. It is never replaced on its own: every node trusts it.
    #[error(
        "The stored private key of the cluster CA cannot be decrypted with this server's \
         encryption keys: {reason}"
    )]
    Unreadable { reason: String },
    /// There is none yet, and this server's key does not fit the stored
    /// secrets. A CA made with it could not be read once the right one is back.
    #[error(
        "No cluster CA was made, because it is not clear that this server runs with the right \
         encryption key. Put the original encryption_key file back and restart, or keep this one \
         as the notice in the console says"
    )]
    KeyDoubted,
}

fn unreadable(error: &dyn std::fmt::Display) -> ClusterCaError {
    ClusterCaError::Unreadable {
        reason: error.to_string(),
    }
}

fn decrypt_key(
    encryption_service: &EncryptionService,
    encrypted: &str,
) -> Result<String, ClusterCaError> {
    let bytes = encryption_service
        .decrypt(encrypted)
        .map_err(|error| unreadable(&error))?;
    String::from_utf8(bytes).map_err(|error| unreadable(&error))
}

/// Return the existing cluster CA or initialize it transactionally.
///
/// The generated candidate is persisted through a locked settings-row update.
/// If another request wins the race, both callers receive the winner's CA.
pub async fn ensure_cluster_ca(
    config_service: &ConfigService,
    encryption_service: &EncryptionService,
) -> Result<ClusterCa, ClusterCaError> {
    let settings = config_service.get_settings().await?;

    match (
        settings.multi_node.cluster_ca_cert_pem.as_deref(),
        settings.multi_node.cluster_ca_key_encrypted.as_deref(),
    ) {
        (Some(cert), Some(encrypted_key)) => {
            return Ok(ClusterCa {
                cert_pem: cert.to_string(),
                key_pem: decrypt_key(encryption_service, encrypted_key)?,
            });
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(crate::ConfigServiceError::InvalidConfiguration {
                details: "cluster CA settings are incomplete; refusing automatic replacement"
                    .to_string(),
            }
            .into());
        }
        (None, None) => {}
    }
    if config_service
        .encryption_key_is_doubted(encryption_service)
        .await?
    {
        return Err(ClusterCaError::KeyDoubted);
    }

    let generated = temps_core::node_pki::generate_cluster_ca()
        .map_err(|error| ClusterCaError::Pki(error.to_string()))?;
    let encrypted_key = encryption_service
        .encrypt_in("settings.data/multi_node", generated.key_pem.as_bytes())
        .map_err(|error| ClusterCaError::Encryption(error.to_string()))?;
    let (cert_pem, encrypted_key) = config_service
        .initialize_cluster_ca_material(generated.cert_pem, encrypted_key)
        .await?;

    Ok(ClusterCa {
        cert_pem,
        key_pem: decrypt_key(encryption_service, &encrypted_key)?,
    })
}

/// Generate and atomically activate a replacement cluster trust root.
pub async fn rotate_cluster_ca(
    config_service: &ConfigService,
    encryption_service: &EncryptionService,
    expected_fingerprint: &str,
) -> Result<(ClusterCa, ClusterCaRotationResult), ClusterCaError> {
    let generated = temps_core::node_pki::generate_cluster_ca()
        .map_err(|error| ClusterCaError::Pki(error.to_string()))?;
    let encrypted_key = encryption_service
        .encrypt_in("settings.data/multi_node", generated.key_pem.as_bytes())
        .map_err(|error| ClusterCaError::Encryption(error.to_string()))?;
    let result = config_service
        .rotate_cluster_ca_material(
            expected_fingerprint,
            generated.cert_pem.clone(),
            encrypted_key,
        )
        .await?;

    Ok((
        ClusterCa {
            cert_pem: generated.cert_pem,
            key_pem: generated.key_pem,
        },
        result,
    ))
}
