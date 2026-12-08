// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The cached OpenSSL identity installed on each TLS connection.

use super::*;
use crate::tls_cert_loader::TlsIdentity;
use pingora_openssl::pkey::PKey;
use pingora_openssl::ssl::{Ssl, SslContext, SslMethod, SslVerifyMode};
use pingora_openssl::x509::X509;
use std::os::unix::net::UnixStream;

fn identity(host: &str) -> TlsIdentity {
    let leaf = rcgen::generate_simple_self_signed(vec![host.to_string()]).unwrap();
    let intermediate = rcgen::generate_simple_self_signed(vec!["ca.example.com".into()]).unwrap();
    TlsIdentity {
        chain: vec![
            X509::from_der(leaf.cert.der()).unwrap(),
            X509::from_der(intermediate.cert.der()).unwrap(),
        ],
        key: PKey::private_key_from_der(&leaf.signing_key.serialize_der()).unwrap(),
    }
}

/// Completes a handshake with a server connection that `use_identity`
/// configured, and returns the certificates the client received, leaf first,
/// as DER.
fn served_chain(identity: &TlsIdentity) -> Vec<Vec<u8>> {
    let (server_io, client_io) = UnixStream::pair().unwrap();
    let server_context = SslContext::builder(SslMethod::tls_server())
        .unwrap()
        .build();
    let mut server = Ssl::new(&server_context).unwrap();
    use_identity(&mut server, identity).unwrap();
    let accept = std::thread::spawn(move || {
        let mut stream = server.accept(server_io).unwrap();
        // Let the client finish reading the handshake before closing.
        let _ = stream.shutdown();
    });

    let mut client_context = SslContext::builder(SslMethod::tls_client()).unwrap();
    // The test chain is self-signed; this only checks what the server sends.
    client_context.set_verify(SslVerifyMode::NONE);
    let client = Ssl::new(&client_context.build()).unwrap();
    let stream = client.connect(client_io).unwrap();
    let chain = stream
        .ssl()
        .peer_cert_chain()
        .expect("the server sent a certificate chain")
        .iter()
        .map(|cert| cert.to_der().unwrap())
        .collect();
    drop(stream);
    accept.join().unwrap();
    chain
}

#[test]
fn every_connection_gets_the_cached_chain_and_key() {
    let identity = identity("app.example.com");
    let expected: Vec<Vec<u8>> = identity
        .chain
        .iter()
        .map(|cert| cert.to_der().unwrap())
        .collect();

    // Two connections share the cached objects; the first one ending must not
    // take the chain or the key away from the second.
    for _ in 0..2 {
        assert_eq!(served_chain(&identity), expected);
    }
}

#[test]
fn a_key_for_another_certificate_is_refused() {
    let mut mismatched = identity("app.example.com");
    mismatched.key = identity("other.example.com").key;
    let context = SslContext::builder(SslMethod::tls_server())
        .unwrap()
        .build();
    let mut ssl = Ssl::new(&context).unwrap();

    assert!(use_identity(&mut ssl, &mismatched).is_err());
}
