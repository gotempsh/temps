// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The TLS versions and key exchange the public HTTPS listener negotiates
//! (ADR-129), measured against a real Pingora listener built from [`public_tls_settings`].

use super::public_tls_settings;
use async_trait::async_trait;
use pingora_core::apps::ServerApp;
use pingora_core::listeners::TlsAccept;
use pingora_core::protocols::tls::TlsRef;
use pingora_core::protocols::Stream;
use pingora_core::server::ShutdownWatch;
use pingora_core::services::listening::Service;
use pingora_core::services::Service as _;
use pingora_openssl::pkey::{PKey, Private};
use pingora_openssl::x509::X509;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::NamedGroup;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const HOST: &str = "app.example.test";

/// Serves one certificate whatever name is asked for, in place of the
/// database lookup `DynamicCertLoader` does.
struct OneCertificate {
    certificate: X509,
    key: PKey<Private>,
}

#[async_trait]
impl TlsAccept for OneCertificate {
    async fn certificate_callback(&self, ssl: &mut TlsRef) {
        use pingora_openssl::ext;
        ext::ssl_use_certificate(ssl, &self.certificate).expect("use the certificate");
        ext::ssl_use_private_key(ssl, &self.key).expect("use the key");
    }
}

/// Finishes the TLS handshake and closes the connection.
struct CloseAfterHandshake;

#[async_trait]
impl ServerApp for CloseAfterHandshake {
    async fn process_new(
        self: &Arc<Self>,
        _session: Stream,
        _shutdown: &ShutdownWatch,
    ) -> Option<Stream> {
        None
    }
}

/// A running listener with the proxy's TLS settings, and the CA that signed
/// the certificate it serves.
struct PublicListener {
    address: SocketAddr,
    ca_pem: String,
    shutdown: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for PublicListener {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.task.abort();
    }
}

async fn public_listener() -> PublicListener {
    let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
    let sans = [HOST.to_string()];
    let csr = temps_core::node_pki::generate_node_keypair_csr(HOST, &sans).unwrap();
    let leaf = temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
        .unwrap();
    let callbacks = OneCertificate {
        certificate: X509::from_pem(leaf.cert_pem.as_bytes()).unwrap(),
        key: PKey::private_key_from_pem(csr.key_pem.as_bytes()).unwrap(),
    };

    // Pingora binds the address itself and does not report the port, so a
    // free one is picked first.
    let address = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap()
    };
    let mut service = Service::new("public TLS test".to_string(), CloseAfterHandshake);
    service.add_tls_with_settings(
        &address.to_string(),
        None,
        public_tls_settings(Box::new(callbacks)).unwrap(),
    );
    let (shutdown, watch) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move { service.start_service(None, watch, 1).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::net::TcpStream::connect(address).await.is_err() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the listener never came up on {address}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    PublicListener {
        address,
        ca_pem: ca.cert_pem,
        shutdown,
        task,
    }
}

/// Handshake with the listener as a client on `provider`, verifying its
/// certificate, and return the TLS version and key exchange group agreed.
async fn key_exchange(
    listener: &PublicListener,
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> (rustls::ProtocolVersion, NamedGroup) {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(listener.ca_pem.as_bytes()).unwrap())
        .unwrap();
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let address = listener.address;
    tokio::task::spawn_blocking(move || {
        let mut connection =
            rustls::ClientConnection::new(Arc::new(config), ServerName::try_from(HOST).unwrap())
                .unwrap();
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        while connection.is_handshaking() {
            connection
                .complete_io(&mut socket)
                .expect("the listener completes the handshake");
        }
        (
            connection.protocol_version().expect("a version is agreed"),
            connection
                .negotiated_key_exchange_group()
                .expect("a group is agreed")
                .name(),
        )
    })
    .await
    .unwrap()
}

/// A visitor that offers the post-quantum hybrid, as current browsers do,
/// gets it: OpenSSL's default group list puts X25519MLKEM768 first and the
/// proxy does not narrow it.
#[tokio::test(flavor = "multi_thread")]
async fn the_public_listener_agrees_on_the_hybrid_key_exchange_when_the_visitor_offers_it() {
    let listener = public_listener().await;
    assert_eq!(
        key_exchange(&listener, temps_core::tls_provider::crypto_provider()).await,
        (rustls::ProtocolVersion::TLSv1_3, NamedGroup::X25519MLKEM768)
    );
}

/// The hybrid is preferred, not required: a visitor with classical key
/// exchange only is served as before.
#[tokio::test(flavor = "multi_thread")]
async fn the_public_listener_still_serves_a_classical_only_visitor() {
    let listener = public_listener().await;
    #[allow(
        clippy::disallowed_methods,
        deprecated,
        reason = "ring is the classical-only client: it has no ML-KEM"
    )]
    let classical = Arc::new(rustls::crypto::CryptoProvider {
        // The order of ring's key exchange groups before rustls 0.23.48, which
        // every release from before the switch shipped with.
        kx_groups: vec![
            rustls::crypto::ring::kx_group::X25519,
            rustls::crypto::ring::kx_group::SECP256R1,
            rustls::crypto::ring::kx_group::SECP384R1,
        ],
        ..rustls::crypto::ring::default_provider()
    });
    assert_eq!(
        key_exchange(&listener, classical).await,
        (rustls::ProtocolVersion::TLSv1_3, NamedGroup::X25519)
    );
}

/// Handshake with the listener at `address` as a client that speaks only
/// `version`. `Err` holds the reason it failed.
fn handshake_on(
    address: SocketAddr,
    version: pingora_openssl::ssl::SslVersion,
) -> Result<(), String> {
    use pingora_openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};

    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    // The certificate is not what is tested, and OpenSSL's default security
    // level would stop this client from offering TLS 1.0 or 1.1 at all.
    builder.set_verify(SslVerifyMode::NONE);
    builder.set_cipher_list("ALL:@SECLEVEL=0").unwrap();
    builder.set_min_proto_version(Some(version)).unwrap();
    builder.set_max_proto_version(Some(version)).unwrap();
    let socket = std::net::TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    builder
        .build()
        .connect(HOST, socket)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The limit is in the listener's own settings. The handshakes below also pass
/// when only Pingora's preset refuses the old versions.
#[test]
fn the_public_listener_sets_tls_1_2_as_its_oldest_version() {
    let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
    let mut settings = public_tls_settings(Box::new(OneCertificate {
        certificate: X509::from_pem(ca.cert_pem.as_bytes()).unwrap(),
        key: PKey::private_key_from_pem(ca.key_pem.as_bytes()).unwrap(),
    }))
    .unwrap();
    assert_eq!(
        settings.min_proto_version(),
        Some(pingora_openssl::ssl::SslVersion::TLS1_2)
    );
}

/// TLS 1.0 and 1.1 are refused by the listener, and TLS 1.2 is the oldest
/// version it serves.
#[tokio::test(flavor = "multi_thread")]
async fn the_public_listener_refuses_tls_before_1_2() {
    use pingora_openssl::ssl::SslVersion;

    let listener = public_listener().await;
    let address = listener.address;
    tokio::task::spawn_blocking(move || {
        handshake_on(address, SslVersion::TLS1_2).expect("TLS 1.2 is served");
        for old in [SslVersion::TLS1, SslVersion::TLS1_1] {
            let refusal = handshake_on(address, old).expect_err("an old version is refused");
            assert!(
                refusal.contains("alert protocol version"),
                "{old:?} has to be refused by the listener for its version: {refusal}"
            );
        }
    })
    .await
    .unwrap();
}
