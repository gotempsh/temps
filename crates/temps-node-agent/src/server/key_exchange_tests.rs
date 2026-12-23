// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The key exchange the agent's mTLS listener negotiates (ADR-129): the
//! post-quantum hybrid with a control plane on this release, a classical
//! group with one on the previous release.

use super::build_tls_server_config;
use std::sync::Arc;

/// A node agent's leaf and key on disk, and the cluster CA that issued
/// them, as enrollment leaves them.
struct AgentIdentity {
    ca: temps_core::node_pki::ClusterCa,
    _dir: tempfile::TempDir,
    server: rustls::ServerConfig,
}

/// The agent's own mTLS configuration ([`build_tls_server_config`]) for a
/// node registered as `worker`.
fn agent_identity() -> AgentIdentity {
    // `temps` installs the process provider at startup.
    temps_core::tls_provider::install_default();
    let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
    let sans = ["worker".to_string()];
    let csr = temps_core::node_pki::generate_node_keypair_csr("worker", &sans).unwrap();
    let leaf = temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key, ca_path) = (
        dir.path().join("node.pem"),
        dir.path().join("node.key"),
        dir.path().join("ca.pem"),
    );
    std::fs::write(&cert, leaf.cert_pem).unwrap();
    std::fs::write(&key, csr.key_pem).unwrap();
    std::fs::write(&ca_path, &ca.cert_pem).unwrap();
    let server = build_tls_server_config(&cert, &key, &ca_path).unwrap();
    AgentIdentity {
        ca,
        _dir: dir,
        server,
    }
}

/// The control plane's client identity, as `cluster_ca::cp_client_identity`
/// builds it: a leaf from the cluster CA followed by its key.
fn control_plane_identity(ca: &temps_core::node_pki::ClusterCa) -> (String, String) {
    let csr = temps_core::node_pki::generate_node_keypair_csr("control-plane", &[]).unwrap();
    let leaf =
        temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &[]).unwrap();
    (leaf.cert_pem, csr.key_pem)
}

/// Run `client` and `server` against each other in memory until the
/// handshake finishes, and return the key exchange group each end
/// reports, client first.
pub(crate) fn key_exchange(
    mut client: rustls::ClientConnection,
    mut server: rustls::ServerConnection,
) -> (rustls::NamedGroup, rustls::NamedGroup) {
    for _ in 0..16 {
        let mut flight = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut flight).unwrap();
        }
        // `read_tls` takes what fits its buffer, not the whole flight.
        let mut unread = flight.as_slice();
        while !unread.is_empty() {
            server.read_tls(&mut unread).unwrap();
            server.process_new_packets().expect("the server accepts");
        }
        let mut flight = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut flight).unwrap();
        }
        let mut unread = flight.as_slice();
        while !unread.is_empty() {
            client.read_tls(&mut unread).unwrap();
            client.process_new_packets().expect("the client accepts");
        }
        if !client.is_handshaking() && !server.is_handshaking() {
            let group = |group: Option<&'static dyn rustls::crypto::SupportedKxGroup>| {
                group.expect("a finished handshake has a group").name()
            };
            return (
                group(client.negotiated_key_exchange_group()),
                group(server.negotiated_key_exchange_group()),
            );
        }
    }
    panic!("handshake did not finish");
}

/// Handshake `client` with the agent, which the client knows as `worker`.
fn agent_key_exchange(
    client: rustls::ClientConfig,
    server: rustls::ServerConfig,
) -> (rustls::NamedGroup, rustls::NamedGroup) {
    let name = rustls::pki_types::ServerName::try_from("worker").unwrap();
    key_exchange(
        rustls::ClientConnection::new(Arc::new(client), name).unwrap(),
        rustls::ServerConnection::new(Arc::new(server)).unwrap(),
    )
}

/// The control plane and a node agent, both on this release, exchange
/// keys with the post-quantum hybrid (ADR-129).
#[test]
fn the_control_plane_and_the_agent_agree_on_the_hybrid_key_exchange() {
    let agent = agent_identity();
    let (cert, key) = control_plane_identity(&agent.ca);
    let client = temps_core::node_pki::node_agent_client_config(
        &format!("{cert}\n{key}"),
        &agent.ca.cert_pem,
        "worker",
    )
    .unwrap();
    assert_eq!(
        agent_key_exchange(client, agent.server),
        (
            rustls::NamedGroup::X25519MLKEM768,
            rustls::NamedGroup::X25519MLKEM768
        )
    );
}

/// The hybrid is preferred, not required: while a cluster is upgraded
/// node by node, a control plane on the previous release offers classical
/// groups only, and the agent must still accept it and its certificate.
#[test]
fn a_control_plane_on_the_previous_release_still_reaches_the_agent() {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let agent = agent_identity();
    let (cert, key) = control_plane_identity(&agent.ca);
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(agent.ca.cert_pem.as_bytes()).unwrap())
        .unwrap();
    #[allow(
        clippy::disallowed_methods,
        deprecated,
        reason = "the stand-in for a control plane on a release that still used ring"
    )]
    let previous_release = Arc::new(rustls::crypto::CryptoProvider {
        // The order of ring's key exchange groups before rustls 0.23.48, which
        // every release from before the switch shipped with.
        kx_groups: vec![
            rustls::crypto::ring::kx_group::X25519,
            rustls::crypto::ring::kx_group::SECP256R1,
            rustls::crypto::ring::kx_group::SECP384R1,
        ],
        ..rustls::crypto::ring::default_provider()
    });
    let client = rustls::ClientConfig::builder_with_provider(previous_release)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            vec![CertificateDer::from_pem_slice(cert.as_bytes()).unwrap()],
            PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
        )
        .unwrap();
    assert_eq!(
        agent_key_exchange(client, agent.server),
        (rustls::NamedGroup::X25519, rustls::NamedGroup::X25519)
    );
}
