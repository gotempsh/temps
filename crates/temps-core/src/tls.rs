// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! TLS configuration helpers shared across server-side HTTP clients.
//!
//! Temps defaults to strict TLS verification on every outbound HTTP client.
//! Operators running self-signed certs on a fully trusted internal network
//! can opt in to skipping verification by toggling `insecure_tls` in the
//! application settings (stored in the database).
//!
//! Settings are loaded at server startup and cached in a process-wide
//! `AtomicBool` so that the sync `make_client()` callsites scattered
//! across the codebase don't have to await a DB lookup. The settings UI
//! re-publishes the value via `set_insecure_tls()` whenever it changes.
//!
//! Worker→control-plane traffic that traverses the public internet
//! (e.g. relay-mode `temps join`) MUST run with strict verification —
//! a MitM there would steal the join token and let an attacker register
//! a malicious worker. The opt-in flag is intended only for lab/internal
//! deployments and only applies to *server-side* clients that read this
//! cache. CLI binaries do not consult it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

static INSECURE_TLS: AtomicBool = AtomicBool::new(false);
static WARN_ONCE: Once = Once::new();

/// Returns `true` when the server has been configured to skip TLS
/// certificate verification on outbound HTTP clients.
///
/// Logs a single warning the first time this returns `true` per process
/// so the operator is reminded their traffic is unauthenticated.
pub fn insecure_tls_enabled() -> bool {
    let enabled = INSECURE_TLS.load(Ordering::Relaxed);
    if enabled {
        WARN_ONCE.call_once(|| {
            tracing::warn!(
                "AppSettings.insecure_tls = true — TLS certificate verification is DISABLED \
                 for server-side HTTP clients. This is unsafe on untrusted networks. \
                 Disable it from the settings UI to restore strict verification."
            );
        });
    }
    enabled
}

/// Update the cached opt-in flag from the loaded `AppSettings`.
///
/// Called once at server startup with the persisted value, and again from
/// the settings update handler whenever the operator toggles it.
pub fn set_insecure_tls(enabled: bool) {
    INSECURE_TLS.store(enabled, Ordering::Relaxed);
}

/// Why [`check_root_certificates_pem`] refused a PEM.
#[derive(Debug, thiserror::Error)]
pub enum CertificatePemError {
    #[error("no PEM certificate found in the {length} bytes given")]
    NoCertificate { length: usize },
    #[error("PEM certificate {index} is not valid PEM: {reason}")]
    Encoding { index: usize, reason: String },
    #[error("PEM certificate {index} cannot be a trust root: {reason}")]
    NotATrustRoot { index: usize, reason: String },
}

/// Check that `pem` holds at least one certificate usable as a trust root,
/// and return how many it holds.
///
/// With rustls, `reqwest::Certificate::from_pem` keeps the bytes without
/// reading them, and the client builder later adds whatever certificates it
/// finds, none for text that is not PEM. A malformed CA would then go
/// unnoticed until every connection failed, so callers check it here first
/// and report the reason.
pub fn check_root_certificates_pem(pem: &[u8]) -> Result<usize, CertificatePemError> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;

    let mut roots = rustls::RootCertStore::empty();
    let mut count = 0;
    for (index, certificate) in CertificateDer::pem_slice_iter(pem).enumerate() {
        let certificate = certificate.map_err(|error| CertificatePemError::Encoding {
            index,
            reason: error.to_string(),
        })?;
        roots
            .add(certificate)
            .map_err(|error| CertificatePemError::NotATrustRoot {
                index,
                reason: error.to_string(),
            })?;
        count += 1;
    }
    if count == 0 {
        return Err(CertificatePemError::NoCertificate { length: pem.len() });
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ca_pem() -> String {
        rcgen::generate_simple_self_signed(vec!["ca.internal".to_string()])
            .unwrap()
            .cert
            .pem()
    }

    #[test]
    fn a_certificate_and_a_bundle_are_accepted() {
        let one = ca_pem();
        assert_eq!(check_root_certificates_pem(one.as_bytes()).unwrap(), 1);
        let bundle = format!("{one}{}", ca_pem());
        assert_eq!(check_root_certificates_pem(bundle.as_bytes()).unwrap(), 2);
    }

    #[test]
    fn text_without_a_certificate_is_refused() {
        assert!(matches!(
            check_root_certificates_pem(b"not-a-pem-certificate"),
            Err(CertificatePemError::NoCertificate { length: 21 })
        ));
        assert!(matches!(
            check_root_certificates_pem(b""),
            Err(CertificatePemError::NoCertificate { length: 0 })
        ));
    }

    #[test]
    fn a_certificate_with_a_damaged_body_is_refused() {
        let pem = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert!(matches!(
            check_root_certificates_pem(pem.as_bytes()),
            Err(CertificatePemError::NotATrustRoot { index: 0, .. })
        ));
    }
}
