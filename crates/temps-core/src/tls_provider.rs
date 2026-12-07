// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The rustls crypto provider every Temps TLS connection uses (ADR-126).
//!
//! rustls is compiled with two providers, `ring` and `aws-lc-rs`, so it cannot
//! pick one by itself: a provider is either named when a TLS configuration is
//! built ([`crypto_provider`]) or installed once for the process
//! ([`install_default`]). Both come from here, so the choice is made in one
//! place.
//!
//! The provider is `aws-lc-rs` with the key exchange groups in [`KX_GROUPS`]:
//! X25519MLKEM768, X25519, P-256, P-384, in that order. A connection
//! therefore uses the post-quantum hybrid whenever the peer supports it, and
//! nothing else changes when it does not: the classical groups are still
//! offered and accepted, so a peer on `ring` (a node or control plane on a
//! release from before this provider, or any classical-only client or
//! server) negotiates X25519 or a NIST curve exactly as before. The hybrid is
//! preferred, never required.

use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use std::sync::{Arc, LazyLock};

/// The key exchange groups Temps offers and accepts, most preferred first.
///
/// Named here rather than taken from rustls' defaults, which change between
/// patch releases (0.23.48 moved P-384 ahead of X25519). A client here sends
/// key shares for the hybrid and the first classical group, so X25519 second
/// keeps a classical-only peer on X25519, as with every release from before
/// this provider (whose ring provider listed X25519 first), and spares a peer
/// that supports X25519 only a HelloRetryRequest.
pub const KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    kx_group::X25519MLKEM768,
    kx_group::X25519,
    kx_group::SECP256R1,
    kx_group::SECP384R1,
];

static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    Arc::new(CryptoProvider {
        kx_groups: KX_GROUPS.to_vec(),
        ..aws_lc_rs::default_provider()
    })
});

/// The provider to name when building a rustls configuration:
/// `ClientConfig::builder_with_provider(crypto_provider())`.
///
/// Prefer this over `ClientConfig::builder()` in code that can run outside
/// `temps serve` (a library, a test, a short-lived command), where nothing
/// may have installed a process default yet.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    PROVIDER.clone()
}

/// Make [`crypto_provider`] the process default, which is what
/// `ClientConfig::builder()` / `ServerConfig::builder()` and the libraries
/// that build their own rustls configuration (lettre, bollard, tonic,
/// tungstenite, instant-acme, and a reqwest client built with
/// `use_rustls_tls()`) use.
///
/// A reqwest client built without `use_rustls_tls()` is not among them: it
/// uses the platform's TLS library (the OpenSSL compiled into the binary on
/// Linux), which no rustls provider configures.
///
/// Idempotent: rustls keeps the first provider installed and refuses the
/// rest, so later calls change nothing. If something else installed a
/// provider first and it does not prefer the hybrid, every connection built
/// from the process default would quietly stay classical, so that is logged
/// once.
pub fn install_default() {
    if CryptoProvider::install_default(CryptoProvider::clone(&PROVIDER)).is_ok() {
        return;
    }
    static REPORTED: std::sync::Once = std::sync::Once::new();
    if !CryptoProvider::get_default().is_some_and(|installed| prefers_hybrid(installed)) {
        REPORTED.call_once(|| {
            tracing::warn!(
                "another rustls crypto provider was installed before Temps' own and does not \
                 prefer the X25519MLKEM768 key exchange; TLS connections built from the process \
                 default will use classical key exchange only"
            );
        });
    }
}

/// Whether `provider` offers the post-quantum hybrid before anything else.
fn prefers_hybrid(provider: &CryptoProvider) -> bool {
    provider
        .kx_groups
        .first()
        .is_some_and(|group| group.name() == rustls::NamedGroup::X25519MLKEM768)
}

#[cfg(test)]
pub(crate) mod testing {
    use rustls::NamedGroup;

    /// Run `client` and `server` against each other in memory until the
    /// handshake finishes, and return the key exchange group they agreed on.
    pub(crate) fn complete_handshake(
        client: &mut rustls::ClientConnection,
        server: &mut rustls::ServerConnection,
    ) -> Result<NamedGroup, rustls::Error> {
        // A hello retry adds a round trip, so allow a few more than the two
        // a plain TLS 1.3 handshake takes.
        for _ in 0..16 {
            let mut flight = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut flight).unwrap();
            }
            // `read_tls` takes what fits its buffer, not the whole flight.
            let mut unread = flight.as_slice();
            while !unread.is_empty() {
                server.read_tls(&mut unread).unwrap();
                server.process_new_packets()?;
            }
            let mut flight = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut flight).unwrap();
            }
            let mut unread = flight.as_slice();
            while !unread.is_empty() {
                client.read_tls(&mut unread).unwrap();
                client.process_new_packets()?;
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                let agreed = client
                    .negotiated_key_exchange_group()
                    .expect("a finished handshake has a key exchange group")
                    .name();
                assert_eq!(
                    server.negotiated_key_exchange_group().map(|g| g.name()),
                    Some(agreed),
                    "both ends report the same group"
                );
                return Ok(agreed);
            }
        }
        panic!("handshake did not finish");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use rustls::NamedGroup;

    /// The provider of every release before this module existed.
    #[allow(
        clippy::disallowed_methods,
        deprecated,
        reason = "ring is the stand-in for a release from before the switch: it has no ML-KEM"
    )]
    fn previous_release_provider() -> Arc<CryptoProvider> {
        Arc::new(rustls::crypto::CryptoProvider {
            // The order of ring's key exchange groups before rustls 0.23.48, which
            // every release from before the switch shipped with.
            kx_groups: vec![
                rustls::crypto::ring::kx_group::X25519,
                rustls::crypto::ring::kx_group::SECP256R1,
                rustls::crypto::ring::kx_group::SECP384R1,
            ],
            ..rustls::crypto::ring::default_provider()
        })
    }

    /// A peer that supports one classical group only, like a PostgreSQL
    /// server left on its single default curve.
    fn p256_only_provider() -> Arc<CryptoProvider> {
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider
            .kx_groups
            .retain(|group| group.name() == NamedGroup::secp256r1);
        Arc::new(provider)
    }

    fn self_signed() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = rcgen::CertificateParams::new(vec!["peer.test".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (
            certificate.der().clone(),
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
    }

    /// Handshake a client on `client` with a server on `server`, the client
    /// trusting the server's certificate, and return the agreed group.
    fn agreed_group(client: Arc<CryptoProvider>, server: Arc<CryptoProvider>) -> NamedGroup {
        let (certificate, key) = self_signed();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let server_config = rustls::ServerConfig::builder_with_provider(server)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(client)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut server = rustls::ServerConnection::new(Arc::new(server_config)).unwrap();
        let mut client = rustls::ClientConnection::new(
            Arc::new(client_config),
            ServerName::try_from("peer.test").unwrap(),
        )
        .unwrap();
        testing::complete_handshake(&mut client, &mut server).expect("the handshake completes")
    }

    #[test]
    fn the_hybrid_group_comes_first_and_the_classical_groups_stay() {
        let groups: Vec<NamedGroup> = crypto_provider()
            .kx_groups
            .iter()
            .map(|group| group.name())
            .collect();
        assert_eq!(
            groups,
            [
                NamedGroup::X25519MLKEM768,
                NamedGroup::X25519,
                NamedGroup::secp256r1,
                NamedGroup::secp384r1,
            ],
            "the hybrid first, then X25519 so a classical-only peer's key share is accepted"
        );
    }

    #[test]
    fn only_a_provider_that_puts_the_hybrid_first_counts_as_preferring_it() {
        assert!(prefers_hybrid(&crypto_provider()));
        assert!(!prefers_hybrid(&previous_release_provider()));
        // Offered, but after X25519: a peer that supports both would not
        // pick it.
        let mut hybrid_last = rustls::crypto::aws_lc_rs::default_provider();
        hybrid_last.kx_groups.rotate_left(1);
        assert!(!prefers_hybrid(&hybrid_last));
    }

    #[test]
    fn two_temps_peers_agree_on_the_hybrid() {
        assert_eq!(
            agreed_group(crypto_provider(), crypto_provider()),
            NamedGroup::X25519MLKEM768
        );
    }

    #[test]
    fn a_peer_from_before_the_switch_still_connects_in_either_direction() {
        // An upgraded control plane and a node on the previous release, or
        // the reverse: neither end may be refused, and they agree on the
        // classical group both have always had.
        assert_eq!(
            agreed_group(previous_release_provider(), crypto_provider()),
            NamedGroup::X25519,
            "old client, new server"
        );
        assert_eq!(
            agreed_group(crypto_provider(), previous_release_provider()),
            NamedGroup::X25519,
            "new client, old server"
        );
    }

    #[test]
    fn a_peer_with_a_single_nist_curve_still_connects() {
        // The client's first flight carries key shares for the hybrid and
        // X25519 only, so this goes through a hello retry.
        assert_eq!(
            agreed_group(crypto_provider(), p256_only_provider()),
            NamedGroup::secp256r1
        );
        assert_eq!(
            agreed_group(p256_only_provider(), crypto_provider()),
            NamedGroup::secp256r1
        );
    }

    #[test]
    fn the_process_default_is_this_provider() {
        install_default();
        install_default();
        let default = CryptoProvider::get_default().expect("a default provider is installed");
        assert_eq!(
            default.kx_groups.first().map(|group| group.name()),
            Some(NamedGroup::X25519MLKEM768)
        );
        // What `ClientConfig::builder()` hands to a library that builds its
        // own configuration.
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert_eq!(
            config
                .crypto_provider()
                .kx_groups
                .first()
                .map(|group| group.name()),
            Some(NamedGroup::X25519MLKEM768)
        );
    }
}
