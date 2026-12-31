// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Edge TLS: in-memory certificate store and Pingora TLS callback.
//!
//! Certificates are decrypted from ECIES bundles received during route sync
//! and stored in memory. The `EdgeTlsAccept` callback serves them to Pingora
//! during TLS handshakes based on SNI hostname (with wildcard fallback).

use arc_swap::ArcSwap;
use async_trait::async_trait;
use pingora_core::listeners::TlsAccept;
use pingora_core::protocols::tls::TlsRef;
use pingora_core::OrErr;
use pingora_openssl::pkey::PKey;
use pingora_openssl::ssl::NameType;
use pingora_openssl::x509::X509;
use rustls_pemfile;
use std::collections::HashMap;
use std::io::BufReader;
use std::sync::Arc;
use tracing::{debug, warn};

use crate::route_table::{EdgeCertBundle, EdgeCertificates};

/// Parsed certificate data ready for Pingora's OpenSSL callback.
struct CertEntry {
    /// DER-encoded certificate chain
    certs_der: Vec<Vec<u8>>,
    /// DER-encoded private key
    key_der: Vec<u8>,
    /// SHA-256 fingerprint for change detection
    fingerprint: String,
    /// For a wildcard entry (`*.example.com`): whether its certificate also
    /// lists the base name (`example.com`), which Temps orders it with. Read
    /// once when the entry is parsed, so a handshake never parses a
    /// certificate. Always false for an exact entry.
    lists_base_name: bool,
}

impl CertEntry {
    fn new(domain: &str, certs_der: Vec<Vec<u8>>, key_der: Vec<u8>, fingerprint: String) -> Self {
        let lists_base_name = domain.strip_prefix("*.").is_some_and(|base| {
            certs_der
                .first()
                .is_some_and(|leaf| temps_core::certificate_names::der_lists_dns_name(leaf, base))
        });
        Self {
            certs_der,
            key_der,
            fingerprint,
            lists_base_name,
        }
    }
}

/// Thread-safe in-memory certificate store for the edge proxy.
///
/// Certificates live only in memory — never written to disk on the edge node.
/// Updated atomically during each route sync cycle. The TLS handshake path
/// reads a lock-free `ArcSwap` snapshot; the sync loop swaps in a new map.
pub struct EdgeCertStore {
    inner: ArcSwap<HashMap<String, Arc<CertEntry>>>,
}

impl Default for EdgeCertStore {
    fn default() -> Self {
        Self::new()
    }
}

/// First 12 characters of a fingerprint for log lines, or all of it when
/// it is shorter (the value comes from the origin and is not validated).
fn short_fingerprint(fingerprint: &str) -> &str {
    fingerprint.get(..12).unwrap_or(fingerprint)
}

impl EdgeCertStore {
    pub fn new() -> Self {
        Self {
            inner: ArcSwap::from_pointee(HashMap::new()),
        }
    }

    /// Update certificates from decrypted ECIES bundles.
    ///
    /// Only re-parses certificates whose fingerprint has changed.
    /// `edge_private_key_b64` is the edge node's X25519 private key.
    pub fn update_from_sync(
        &self,
        certificates: &EdgeCertificates,
        edge_private_key_b64: &str,
    ) -> usize {
        // Check which certs need updating based on fingerprint
        let needs_update: Vec<&EdgeCertBundle> = {
            let store = self.inner.load();
            certificates
                .bundles
                .iter()
                .filter(|b| {
                    store
                        .get(&b.domain)
                        .map(|existing| existing.fingerprint != b.fingerprint)
                        .unwrap_or(true)
                })
                .collect()
        };

        if needs_update.is_empty() {
            return 0;
        }

        // Decrypt and parse outside the swap: the expensive work runs once,
        // not once per `rcu` retry.
        let mut parsed: Vec<(String, Arc<CertEntry>)> = Vec::with_capacity(needs_update.len());
        for bundle in needs_update {
            let ecies_bundle = temps_core::ecies::EncryptedBundle {
                ciphertext: bundle.ciphertext.clone(),
                nonce: bundle.nonce.clone(),
            };

            let plaintext = match temps_core::ecies::decrypt_bundle(
                edge_private_key_b64,
                &certificates.ephemeral_public_key,
                &ecies_bundle,
            ) {
                Ok(p) => p,
                Err(e) => {
                    warn!("Failed to decrypt cert bundle for {}: {}", bundle.domain, e);
                    continue;
                }
            };

            let payload = match String::from_utf8(plaintext) {
                Ok(s) => s,
                Err(_) => {
                    warn!("Decrypted cert for {} is not valid UTF-8", bundle.domain);
                    continue;
                }
            };

            // Parse PEM cert chain and private key from the combined payload
            match parse_pem_payload(&payload) {
                Ok((certs_der, key_der)) => {
                    debug!(
                        "Updated certificate for {} ({} cert(s), fingerprint={})",
                        bundle.domain,
                        certs_der.len(),
                        short_fingerprint(&bundle.fingerprint)
                    );
                    parsed.push((
                        bundle.domain.clone(),
                        Arc::new(CertEntry::new(
                            &bundle.domain,
                            certs_der,
                            key_der,
                            bundle.fingerprint.clone(),
                        )),
                    ));
                }
                Err(e) => {
                    warn!("Failed to parse cert PEM for {}: {}", bundle.domain, e);
                }
            }
        }

        if parsed.is_empty() {
            return 0;
        }

        self.inner.rcu(|current| {
            let mut next = HashMap::clone(current);
            for (domain, entry) in &parsed {
                next.insert(domain.clone(), Arc::clone(entry));
            }
            next
        });

        parsed.len()
    }

    /// Look up a certificate by SNI hostname: exact match, then the
    /// one-label wildcard covering it, then the wildcard named after the SNI
    /// itself when its certificate lists the SNI (`example.com` from
    /// `*.example.com`, which Temps orders with its base name). The same
    /// order as the control plane's proxy
    /// (`temps_entities::domains::wildcard_covering`, `base_name_wildcard`).
    fn lookup(&self, sni: &str) -> Option<Arc<CertEntry>> {
        let store = self.inner.load();

        // Exact match
        if let Some(entry) = store.get(sni) {
            return Some(Arc::clone(entry));
        }

        let (label, parent) = sni.split_once('.')?;
        // Wildcard fallback: app.example.com -> *.example.com
        if let Some(entry) = store.get(&format!("*.{}", parent)) {
            return Some(Arc::clone(entry));
        }

        // Base-name wildcard: example.com -> *.example.com, only when listed.
        if label.is_empty() || label == "*" || parent.is_empty() {
            return None;
        }
        store
            .get(&format!("*.{}", sni))
            .filter(|entry| entry.lists_base_name)
            .cloned()
    }

    /// Number of certificates in the store.
    pub fn len(&self) -> usize {
        self.inner.load().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// List all domains with certificates (for debugging).
    pub fn domains(&self) -> Vec<String> {
        self.inner.load().keys().cloned().collect()
    }
}

/// Parse a combined PEM payload (cert chain + private key) into DER bytes.
fn parse_pem_payload(payload: &str) -> Result<(Vec<Vec<u8>>, Vec<u8>), String> {
    let mut reader = BufReader::new(payload.as_bytes());
    let mut certs_der = Vec::new();
    let mut key_der: Option<Vec<u8>> = None;

    loop {
        match rustls_pemfile::read_one(&mut reader) {
            Ok(Some(rustls_pemfile::Item::X509Certificate(cert))) => {
                certs_der.push(cert.to_vec());
            }
            Ok(Some(rustls_pemfile::Item::Pkcs1Key(key))) => {
                key_der = Some(key.secret_pkcs1_der().to_vec());
            }
            Ok(Some(rustls_pemfile::Item::Pkcs8Key(key))) => {
                key_der = Some(key.secret_pkcs8_der().to_vec());
            }
            Ok(Some(rustls_pemfile::Item::Sec1Key(key))) => {
                key_der = Some(key.secret_sec1_der().to_vec());
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(e) => return Err(format!("PEM parse error: {}", e)),
        }
    }

    if certs_der.is_empty() {
        return Err("No certificates found in PEM".to_string());
    }
    let key = key_der.ok_or("No private key found in PEM")?;

    Ok((certs_der, key))
}

/// Pingora TLS callback that serves certificates from the `EdgeCertStore`.
///
/// Mirrors `DynamicCertLoader` in `temps-proxy/src/server.rs`.
pub struct EdgeTlsAccept {
    cert_store: Arc<EdgeCertStore>,
}

impl EdgeTlsAccept {
    pub fn new(cert_store: Arc<EdgeCertStore>) -> Self {
        Self { cert_store }
    }
}

#[async_trait]
impl TlsAccept for EdgeTlsAccept {
    async fn certificate_callback(&self, ssl_ref: &mut TlsRef) -> () {
        use pingora_openssl::ext;
        use pingora_openssl::ssl::SslRef;

        let ssl: &mut SslRef = unsafe { std::mem::transmute(ssl_ref) };

        let sni = ssl
            .servername(NameType::HOST_NAME)
            .unwrap_or("default")
            .to_string();

        debug!("Edge TLS callback for SNI: {}", sni);

        let entry = match self.cert_store.lookup(&sni) {
            Some(entry) => entry,
            None => {
                debug!("No certificate for SNI: {}", sni);
                return;
            }
        };

        // Load certificate chain
        for (i, cert_bytes) in entry.certs_der.iter().enumerate() {
            match X509::from_der(cert_bytes) {
                Ok(cert) => {
                    if i == 0 {
                        if let Err(e) = ext::ssl_use_certificate(ssl, &cert) {
                            debug!("Failed to set leaf cert for {}: {}", sni, e);
                            return;
                        }
                    } else if let Err(e) = ext::ssl_add_chain_cert(ssl, &cert) {
                        debug!("Failed to add chain cert {} for {}: {}", i, sni, e);
                        return;
                    }
                }
                Err(e) => {
                    debug!("Failed to parse cert {} for {}: {}", i, sni, e);
                    return;
                }
            }
        }

        // Load private key
        match PKey::private_key_from_der(&entry.key_der) {
            Ok(pkey) => {
                if let Err(e) = ext::ssl_use_private_key(ssl, &pkey) {
                    debug!("Failed to set private key for {}: {}", sni, e);
                }
            }
            Err(e) => {
                debug!("Failed to parse private key for {}: {}", sni, e);
            }
        }

        debug!("Edge TLS configured for {}", sni);
    }
}

/// The TLS settings of the edge listener: certificates come from
/// `cert_store` per handshake, and HTTP/2 is offered through ALPN.
///
/// No key exchange group list is set, on purpose: the listener then offers
/// what the linked OpenSSL offers by default, which for the vendored OpenSSL
/// 3.6 is the X25519MLKEM768 hybrid first and the classical groups after it
/// (ADR-129). The tests below hold both halves of that against a real
/// listener.
pub(crate) fn listener_tls_settings(
    cert_store: Arc<EdgeCertStore>,
) -> pingora_core::Result<pingora_core::listeners::tls::TlsSettings> {
    let callbacks: Box<dyn TlsAccept + Send + Sync> = Box::new(EdgeTlsAccept::new(cert_store));
    let mut settings = pingora_core::listeners::tls::TlsSettings::with_callbacks(callbacks)?;
    // TLS 1.0 and 1.1 are refused. Set here rather than left to the preset
    // Pingora starts from, which a release could change.
    settings
        .set_min_proto_version(Some(pingora_openssl::ssl::SslVersion::TLS1_2))
        .or_err(
            pingora_core::ErrorType::InternalError,
            "could not set TLS 1.2 as the oldest version of the edge listener",
        )?;
    settings.enable_h2();
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::Duration;

    #[test]
    fn test_cert_store_empty() {
        let store = EdgeCertStore::new();
        assert!(store.is_empty());
        assert!(store.lookup("example.com").is_none());
    }

    #[test]
    fn test_cert_store_len() {
        let store = EdgeCertStore::new();
        assert_eq!(store.len(), 0);
    }

    fn insert_for_test(store: &EdgeCertStore, domain: &str, fingerprint: &str) {
        store.inner.rcu(|current| {
            let mut next = HashMap::clone(current);
            next.insert(
                domain.to_string(),
                Arc::new(CertEntry {
                    certs_der: vec![vec![1, 2, 3]],
                    key_der: vec![4, 5, 6],
                    fingerprint: fingerprint.to_string(),
                    lists_base_name: false,
                }),
            );
            next
        });
    }

    #[test]
    fn test_lookup_exact_then_wildcard() {
        let store = EdgeCertStore::new();
        insert_for_test(&store, "app.example.com", "exact");
        insert_for_test(&store, "*.example.com", "wildcard");

        let exact = store.lookup("app.example.com").unwrap();
        assert_eq!(exact.fingerprint, "exact");
        let wildcard = store.lookup("other.example.com").unwrap();
        assert_eq!(wildcard.fingerprint, "wildcard");
        // Single-level only, and no match for a dotless name.
        assert!(store.lookup("a.b.example.com").is_none());
        assert!(store.lookup("localhost").is_none());
    }

    /// A certificate for `names` as DER, signed by a throwaway cluster CA.
    fn der_for(names: &[&str]) -> Vec<u8> {
        use rustls::pki_types::pem::PemObject;
        let sans: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let ca = temps_core::node_pki::generate_cluster_ca().expect("cluster CA");
        let csr = temps_core::node_pki::generate_node_keypair_csr(names[0], &sans).expect("csr");
        let leaf =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
                .expect("sign leaf");
        rustls::pki_types::CertificateDer::from_pem_slice(leaf.cert_pem.as_bytes())
            .expect("leaf DER")
            .to_vec()
    }

    fn insert_parsed(store: &EdgeCertStore, domain: &str, names: &[&str], fingerprint: &str) {
        let entry = Arc::new(CertEntry::new(
            domain,
            vec![der_for(names)],
            vec![4, 5, 6],
            fingerprint.to_string(),
        ));
        store.inner.rcu(|current| {
            let mut next = HashMap::clone(current);
            next.insert(domain.to_string(), Arc::clone(&entry));
            next
        });
    }

    /// #2407: the apex is served from the wildcard certificate that lists it.
    #[test]
    fn test_lookup_serves_the_base_name_a_wildcard_lists() {
        let store = EdgeCertStore::new();
        insert_parsed(
            &store,
            "*.example.com",
            &["*.example.com", "example.com"],
            "wildcard",
        );

        assert_eq!(store.lookup("example.com").unwrap().fingerprint, "wildcard");
        assert_eq!(
            store.lookup("app.example.com").unwrap().fingerprint,
            "wildcard"
        );
        assert!(store.lookup("example.org").is_none());
    }

    /// An imported wildcard that does not list its base name never serves it.
    #[test]
    fn test_lookup_skips_a_base_name_the_wildcard_omits() {
        let store = EdgeCertStore::new();
        insert_parsed(&store, "*.example.com", &["*.example.com"], "wildcard");

        assert!(store.lookup("example.com").is_none());
        assert_eq!(
            store.lookup("app.example.com").unwrap().fingerprint,
            "wildcard"
        );
    }

    /// An exact entry for the apex wins over its base-name wildcard.
    #[test]
    fn test_exact_apex_wins_over_the_base_name_wildcard() {
        let store = EdgeCertStore::new();
        insert_parsed(
            &store,
            "*.example.com",
            &["*.example.com", "example.com"],
            "wildcard",
        );
        insert_for_test(&store, "example.com", "exact");

        assert_eq!(store.lookup("example.com").unwrap().fingerprint, "exact");
    }

    #[test]
    fn test_unchanged_fingerprint_is_not_reparsed() {
        let store = EdgeCertStore::new();
        insert_for_test(&store, "app.example.com", "fp-1");
        let certificates = EdgeCertificates {
            ephemeral_public_key: String::new(),
            bundles: vec![EdgeCertBundle {
                domain: "app.example.com".to_string(),
                ciphertext: "not-decryptable".to_string(),
                nonce: String::new(),
                fingerprint: "fp-1".to_string(),
            }],
        };
        assert_eq!(store.update_from_sync(&certificates, "unused"), 0);
        assert_eq!(store.lookup("app.example.com").unwrap().fingerprint, "fp-1");
    }

    #[test]
    fn test_undecryptable_bundle_with_short_fingerprint_does_not_panic() {
        let store = EdgeCertStore::new();
        let certificates = EdgeCertificates {
            ephemeral_public_key: "invalid".to_string(),
            bundles: vec![EdgeCertBundle {
                domain: "app.example.com".to_string(),
                ciphertext: "invalid".to_string(),
                nonce: "invalid".to_string(),
                fingerprint: "short".to_string(),
            }],
        };
        assert_eq!(store.update_from_sync(&certificates, "invalid"), 0);
        assert!(store.is_empty());
    }

    #[test]
    fn test_short_fingerprint() {
        assert_eq!(short_fingerprint("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_fingerprint("abc"), "abc");
        assert_eq!(short_fingerprint("ééééééééééé"), "éééééé");
    }

    /// Finishes the TLS handshake and closes the connection.
    struct CloseAfterHandshake;

    #[async_trait]
    impl pingora_core::apps::ServerApp for CloseAfterHandshake {
        async fn process_new(
            self: &Arc<Self>,
            _session: pingora_core::protocols::Stream,
            _shutdown: &pingora_core::server::ShutdownWatch,
        ) -> Option<pingora_core::protocols::Stream> {
            None
        }
    }

    const HOST: &str = "app.example.test";

    /// A running listener built from [`listener_tls_settings`], serving a
    /// certificate for [`HOST`] out of the store.
    struct EdgeListener {
        address: SocketAddr,
        ca_pem: String,
        shutdown: tokio::sync::watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for EdgeListener {
        fn drop(&mut self) {
            let _ = self.shutdown.send(true);
            self.task.abort();
        }
    }

    async fn edge_listener() -> EdgeListener {
        use pingora_core::services::Service as _;
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};

        let ca = temps_core::node_pki::generate_cluster_ca().unwrap();
        let sans = [HOST.to_string()];
        let csr = temps_core::node_pki::generate_node_keypair_csr(HOST, &sans).unwrap();
        let leaf =
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
                .unwrap();
        let store = Arc::new(EdgeCertStore::new());
        store.inner.store(Arc::new(HashMap::from([(
            HOST.to_string(),
            Arc::new(CertEntry {
                certs_der: vec![CertificateDer::from_pem_slice(leaf.cert_pem.as_bytes())
                    .unwrap()
                    .to_vec()],
                key_der: PrivateKeyDer::from_pem_slice(csr.key_pem.as_bytes())
                    .unwrap()
                    .secret_der()
                    .to_vec(),
                fingerprint: "test".to_string(),
                lists_base_name: false,
            }),
        )])));

        // Pingora binds the address itself and does not report the port, so
        // a free one is picked first.
        let address = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap()
        };
        let mut service = pingora_core::services::listening::Service::new(
            "edge TLS test".to_string(),
            CloseAfterHandshake,
        );
        service.add_tls_with_settings(
            &address.to_string(),
            None,
            listener_tls_settings(store).unwrap(),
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
        EdgeListener {
            address,
            ca_pem: ca.cert_pem,
            shutdown,
            task,
        }
    }

    /// Handshake with a listener as a client on `provider`. Returns the TLS
    /// version and key exchange group agreed.
    async fn key_exchange(
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> (rustls::ProtocolVersion, rustls::NamedGroup) {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, ServerName};

        let listener = edge_listener().await;
        let address = listener.address;
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(listener.ca_pem.as_bytes()).unwrap())
            .unwrap();
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tokio::task::spawn_blocking(move || {
            let mut connection = rustls::ClientConnection::new(
                Arc::new(config),
                ServerName::try_from(HOST).unwrap(),
            )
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

    /// A visitor that offers the post-quantum hybrid, as current browsers
    /// do, gets it from the edge listener.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_edge_listener_agrees_on_the_hybrid_key_exchange_when_the_visitor_offers_it() {
        assert_eq!(
            key_exchange(temps_core::tls_provider::crypto_provider()).await,
            (
                rustls::ProtocolVersion::TLSv1_3,
                rustls::NamedGroup::X25519MLKEM768
            )
        );
    }

    /// The hybrid is preferred, not required: a visitor with classical key
    /// exchange only is served as before.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_edge_listener_still_serves_a_classical_only_visitor() {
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
            key_exchange(classical).await,
            (rustls::ProtocolVersion::TLSv1_3, rustls::NamedGroup::X25519)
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

    /// The limit is in the listener's own settings. The handshakes below also
    /// pass when only Pingora's preset refuses the old versions.
    #[test]
    fn the_edge_listener_sets_tls_1_2_as_its_oldest_version() {
        let mut settings = listener_tls_settings(Arc::new(EdgeCertStore::new())).unwrap();
        assert_eq!(
            settings.min_proto_version(),
            Some(pingora_openssl::ssl::SslVersion::TLS1_2)
        );
    }

    /// TLS 1.0 and 1.1 are refused by the listener, and TLS 1.2 is the oldest
    /// version it serves.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_edge_listener_refuses_tls_before_1_2() {
        use pingora_openssl::ssl::SslVersion;

        let listener = edge_listener().await;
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
}
