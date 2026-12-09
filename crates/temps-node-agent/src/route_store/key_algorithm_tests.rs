// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which certificate keys an edge node can load from a synced bundle.

use super::{decrypt_certified_key, PublicIngressCertBundle};

/// The control plane validates an uploaded certificate with the same
/// provider (ADR-129), which accepts P-521 keys. An edge node has to be
/// able to serve whatever the control plane accepted and synced to it.
#[test]
fn certificate_bundle_with_a_p521_key_is_served() {
    const PRIVATE_KEY_B64: &str = "dwdtCnMYpX08FsFyUbJmRd9ML4frwJkqsXf7pR25LCo=";
    const PUBLIC_KEY_B64: &str = "hSDwCYkwp1R0i33ctD73Wg2/Og0mOBr066SpjqqbTmo=";
    // Generated here rather than embedded: no key material in the
    // repository, even one that protects nothing.
    let key =
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P521_SHA512).expect("generate a P-521 key");
    let certificate = rcgen::CertificateParams::new(vec!["app.example.test".to_string()])
        .expect("certificate parameters")
        .self_signed(&key)
        .expect("self-sign the P-521 certificate")
        .pem();
    let key = key.serialize_pem();

    let payload = format!("{certificate}\n{key}");
    let session = temps_core::ecies::EncryptionSession::new(PUBLIC_KEY_B64)
        .expect("create encryption session");
    let encrypted = session.encrypt(payload.as_bytes()).expect("encrypt bundle");
    let bundle = PublicIngressCertBundle {
        domain: "app.example.test".to_string(),
        ciphertext: encrypted.ciphertext.clone(),
        nonce: encrypted.nonce.clone(),
        fingerprint: temps_core::ecies::cert_fingerprint(&certificate),
    };

    let certified_key = decrypt_certified_key(
        PRIVATE_KEY_B64,
        session.ephemeral_public_key(),
        &bundle,
        &encrypted,
    )
    .expect("a P-521 key loads and matches its certificate");
    assert_eq!(
        certified_key.key.algorithm(),
        rustls::SignatureAlgorithm::ECDSA
    );
}
