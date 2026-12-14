// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-cluster certificate authority and per-node certificate issuance for
//! multi-node mTLS (ADR-020 WS-2.1 / WS-1.1).
//!
//! The control plane mints a single per-cluster CA when multi-node is first
//! enabled, storing the CA key encrypted at rest (via `EncryptionService`).
//! At enrollment a worker generates its **own** keypair and a CSR; the control
//! plane signs it with the cluster CA and returns a per-node leaf certificate.
//! The node's private key never leaves the node. Thereafter the agent serves
//! TLS with its leaf and the control plane presents a client certificate the
//! agent pins to the cluster CA — so the bearer token stops being the only
//! secret, the channel is encrypted+mutually-authenticated even in Direct mode,
//! and a malicious relay cannot substitute identities (the enrollment token
//! carries the CA fingerprint, which the node verifies out of band).
//!
//! This module mostly produces/consumes PEM material. The one piece of TLS
//! wiring it owns is [`control_plane_client_config`]: every node verifies the
//! control plane's node API by [`CONTROL_PLANE_SERVER_NAME`], so the rule
//! lives in one place. Wiring the rest into the agent's TLS listener and the
//! enrollment handshake happens in the respective crates.

use rcgen::string::Ia5String;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
    PKCS_ECDSA_P256_SHA256,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use thiserror::Error;

/// The DNS name the control plane's node API certificate carries (ADR 048 D3),
/// and the only name a node that trusts the cluster CA verifies the control
/// plane by.
///
/// The cluster CA also signs every worker's leaf, for the name and addresses
/// the worker registered. Verifying the control plane by the address it is
/// reached at (its mesh address) would therefore accept any worker that ever
/// got a leaf for that address: one that registered with it before the mesh
/// existed, or whose row was later re-bound while the old leaf stayed valid
/// (leaves are not revoked). This name can never be in a worker's leaf:
///
/// - it is longer than [`MAX_NODE_NAME_LEN`], so no registration, past or
///   present, could have used it as a node name, and every address SAN is an
///   IP literal;
/// - registration also refuses it explicitly ([`is_reserved_control_plane_name`]);
/// - it is under `.internal`, which never resolves publicly.
///
/// Changing it breaks every node that verifies by it until the control plane
/// presents the new name: treat it as part of the wire protocol.
pub const CONTROL_PLANE_SERVER_NAME: &str =
    "temps-control-plane.node-api.reserved-identity.cluster-ca.temps.internal";

/// Longest node name registration accepts (one DNS label). Node names become
/// DNS SANs on the node's leaf, so [`CONTROL_PLANE_SERVER_NAME`] is kept
/// longer than this.
pub const MAX_NODE_NAME_LEN: usize = 63;

/// Whether `value` names the control plane's reserved TLS identity, compared
/// the way TLS compares DNS names: ASCII case-insensitively, ignoring a
/// trailing root dot.
pub fn is_reserved_control_plane_name(value: &str) -> bool {
    let value = value.trim();
    let value = value.strip_suffix('.').unwrap_or(value);
    value.eq_ignore_ascii_case(CONTROL_PLANE_SERVER_NAME)
}

/// The Subject Alternative Names of the control plane's node API certificate
/// when it is reached at `address`: [`CONTROL_PLANE_SERVER_NAME`], which nodes
/// verify, and the address itself, which nodes enrolled before the reserved
/// name existed still verify until they are upgraded.
pub fn control_plane_node_api_sans(address: std::net::IpAddr) -> Vec<String> {
    vec![CONTROL_PLANE_SERVER_NAME.to_string(), address.to_string()]
}

/// A TLS client configuration for calls to the control plane from a node that
/// trusts the cluster CA: the certificates in `ca_pem` are the only roots, and
/// the server must present a certificate for [`CONTROL_PLANE_SERVER_NAME`],
/// whatever address or host the request URL names. See the constant for why
/// the URL's host is not what is verified.
pub fn control_plane_client_config(ca_pem: &[u8]) -> Result<rustls::ClientConfig, PkiError> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::CertificateDer;

    let certificates = CertificateDer::pem_slice_iter(ca_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PkiError::PemParse {
            context: "cluster CA for the control-plane client".into(),
            reason: e.to_string(),
        })?;
    client_config_for_roots(certificates, None)
}

/// [`control_plane_client_config`] for a cluster CA certificate in DER (as
/// found in the chain a pinned control plane presented at enrollment).
pub fn control_plane_client_config_from_der(
    ca_der: &[u8],
) -> Result<rustls::ClientConfig, PkiError> {
    client_config_for_roots(
        vec![rustls::pki_types::CertificateDer::from(ca_der.to_vec())],
        None,
    )
}

/// Allow an older IP-only control plane only when its exact leaf certificate
/// was independently pinned by the operator. This is never trust on first use.
/// The chain, validity, IP identity and handshake signatures still verify.
pub fn control_plane_client_config_with_legacy_pin(
    ca_pem: &[u8],
    legacy_leaf_pem: &[u8],
) -> Result<rustls::ClientConfig, PkiError> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let roots = CertificateDer::pem_slice_iter(ca_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PkiError::PemParse {
            context: "cluster CA for the control-plane client".into(),
            reason: e.to_string(),
        })?;
    let pin = CertificateDer::from_pem_slice(legacy_leaf_pem).map_err(|e| PkiError::PemParse {
        context: "independently pinned legacy control-plane leaf".into(),
        reason: e.to_string(),
    })?;
    client_config_for_roots(roots, Some(pin))
}

fn client_config_for_roots(
    certificates: Vec<rustls::pki_types::CertificateDer<'static>>,
    legacy_pin: Option<rustls::pki_types::CertificateDer<'static>>,
) -> Result<rustls::ClientConfig, PkiError> {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in certificates {
        roots.add(certificate).map_err(|e| PkiError::TlsConfig {
            reason: format!("the cluster CA is not a usable trust root: {e}"),
        })?;
    }
    if roots.is_empty() {
        return Err(PkiError::PemParse {
            context: "cluster CA for the control-plane client".into(),
            reason: "no certificate found".into(),
        });
    }
    // Named rather than taken from the process default, which only some
    // binaries install and which rustls cannot infer with two providers
    // compiled in.
    let provider = crate::tls_provider::crypto_provider();
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .map_err(|e| PkiError::TlsConfig {
        reason: format!("cannot build the certificate verifier: {e}"),
    })?;
    let server_name =
        rustls::pki_types::ServerName::try_from(CONTROL_PLANE_SERVER_NAME).map_err(|e| {
            PkiError::TlsConfig {
                reason: format!("'{CONTROL_PLANE_SERVER_NAME}' is not a valid TLS name: {e}"),
            }
        })?;
    let verifier = ReservedNameVerifier {
        inner,
        server_name,
        legacy_pin,
    };
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| PkiError::TlsConfig {
            reason: format!("no usable TLS protocol versions: {e}"),
        })?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    // What reqwest offers when it builds its own rustls config.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// Full WebPKI verification against the cluster CA, for
/// [`CONTROL_PLANE_SERVER_NAME`] instead of the name the connection was opened
/// for. Only the name is replaced: chain, validity, key usage and handshake
/// signatures are checked by the standard verifier.
#[derive(Debug)]
struct ReservedNameVerifier {
    inner: Arc<rustls::client::WebPkiServerVerifier>,
    server_name: rustls::pki_types::ServerName<'static>,
    legacy_pin: Option<rustls::pki_types::CertificateDer<'static>>,
}

impl rustls::client::danger::ServerCertVerifier for ReservedNameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // Only a byte-for-byte operator pin permits IP verification. A worker
        // with the same IP SAN and CA still cannot pass this branch.
        if self.legacy_pin.as_ref() == Some(end_entity)
            && matches!(server_name, rustls::pki_types::ServerName::IpAddress(_))
        {
            return self.inner.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            );
        }
        self.inner.verify_server_cert(
            end_entity,
            intermediates,
            &self.server_name,
            ocsp_response,
            now,
        ).map_err(|error| match error {
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName)
            | rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForNameContext { .. }) => {
                rustls::Error::InvalidCertificate(rustls::CertificateError::Other(
                    rustls::OtherError(Arc::new(std::io::Error::other(
                        "control plane certificate lacks its reserved identity; upgrade and restart the control plane before upgrading workers, or independently pin its exact legacy leaf certificate; automatic IP verification fallback is unsafe",
                    ))),
                ))
            }
            error => error,
        })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// A TLS client configuration for control-plane calls to a node's agent that
/// are dialed at an address other than the one the agent's certificate names
/// (its WireGuard mesh address, see `node_address::node_agent_endpoint`).
///
/// Everything but the name matches the client reqwest builds for a direct
/// call: the cluster CA in `ca_pem` is the only root, `identity_pem` (the
/// control plane's cluster-CA-signed client certificate followed by its key)
/// is presented for client auth, and chain, validity, key usage and handshake
/// signatures are checked by the standard WebPKI verifier. The certificate
/// must be valid for `expected_server_name` — the host of the node's
/// registered address — whatever host the connection was opened for.
pub fn node_agent_client_config(
    identity_pem: &str,
    ca_pem: &str,
    expected_server_name: &str,
) -> Result<rustls::ClientConfig, PkiError> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

    let tls_error = |reason: String| PkiError::TlsConfig {
        reason: format!("node agent '{expected_server_name}': {reason}"),
    };
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
        let certificate = certificate.map_err(|e| PkiError::PemParse {
            context: "cluster CA for the node agent client".into(),
            reason: e.to_string(),
        })?;
        roots
            .add(certificate)
            .map_err(|e| tls_error(format!("the cluster CA is not a usable trust root: {e}")))?;
    }
    if roots.is_empty() {
        return Err(PkiError::PemParse {
            context: "cluster CA for the node agent client".into(),
            reason: "no certificate found".into(),
        });
    }
    let chain = CertificateDer::pem_slice_iter(identity_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PkiError::PemParse {
            context: "control-plane client certificate".into(),
            reason: e.to_string(),
        })?;
    if chain.is_empty() {
        return Err(PkiError::PemParse {
            context: "control-plane client certificate".into(),
            reason: "no certificate found".into(),
        });
    }
    let key =
        PrivateKeyDer::from_pem_slice(identity_pem.as_bytes()).map_err(|e| PkiError::PemParse {
            context: "control-plane client key".into(),
            reason: e.to_string(),
        })?;
    let server_name = ServerName::try_from(expected_server_name.to_string())
        .map_err(|e| tls_error(format!("not a valid TLS server name: {e}")))?;

    // Named rather than taken from the process default, as in
    // `client_config_for_roots`.
    let provider = crate::tls_provider::crypto_provider();
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .map_err(|e| tls_error(format!("cannot build the certificate verifier: {e}")))?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| tls_error(format!("no usable TLS protocol versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedNameVerifier { inner, server_name }))
        .with_client_auth_cert(chain, key)
        .map_err(|e| {
            tls_error(format!(
                "the control-plane client identity is unusable: {e}"
            ))
        })?;
    // What reqwest offers when it builds its own rustls config.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// Full WebPKI verification for a fixed server name instead of the name the
/// connection was opened for. Only the name is replaced.
#[derive(Debug)]
struct PinnedNameVerifier {
    inner: Arc<rustls::client::WebPkiServerVerifier>,
    server_name: rustls::pki_types::ServerName<'static>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedNameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        self.inner.verify_server_cert(
            end_entity,
            intermediates,
            &self.server_name,
            ocsp_response,
            now,
        )
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Classify a SAN string as an IP address or DNS name (rcgen needs typed SANs).
fn san_from_str(s: &str) -> Result<SanType, PkiError> {
    if let Ok(ip) = s.parse::<std::net::IpAddr>() {
        Ok(SanType::IpAddress(ip))
    } else {
        Ia5String::try_from(s.to_string())
            .map(SanType::DnsName)
            .map_err(|e| PkiError::CertBuild(format!("invalid DNS SAN '{s}': {e}")))
    }
}

/// Errors from CA / certificate operations.
#[derive(Debug, Error)]
pub enum PkiError {
    #[error("Failed to generate key pair: {0}")]
    KeyGen(String),

    #[error("Failed to build certificate: {0}")]
    CertBuild(String),

    #[error("Failed to parse PEM ({context}): {reason}")]
    PemParse { context: String, reason: String },

    #[error("Failed to sign node CSR: {reason}")]
    CsrSign { reason: String },

    #[error("Failed to build the TLS client configuration for the control plane: {reason}")]
    TlsConfig { reason: String },
}

/// A freshly minted per-cluster certificate authority. PEM-encoded.
#[derive(Debug, Clone)]
pub struct ClusterCa {
    /// CA certificate (distribute to nodes and the control-plane client so they
    /// can verify each other; this is public).
    pub cert_pem: String,
    /// CA private key — SECRET. The control plane stores this encrypted at rest
    /// and never ships it to a worker.
    pub key_pem: String,
}

/// A node's freshly generated keypair + certificate-signing request. PEM-encoded.
#[derive(Debug, Clone)]
pub struct NodeCsr {
    /// The node's private key — stays on the node, never transmitted.
    pub key_pem: String,
    /// The CSR to send to the control plane for signing.
    pub csr_pem: String,
}

/// Generate a new self-signed cluster CA (ECDSA P-256, long-lived).
///
/// Call this once when multi-node is first enabled; persist the returned
/// `key_pem` encrypted and the `cert_pem` for distribution.
pub fn generate_cluster_ca() -> Result<ClusterCa, PkiError> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| PkiError::KeyGen(e.to_string()))?;

    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|e| PkiError::CertBuild(e.to_string()))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Temps Cluster CA");
    dn.push(DnType::OrganizationName, "Temps");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];

    let ca_cert = params
        .self_signed(&key)
        .map_err(|e| PkiError::CertBuild(e.to_string()))?;

    Ok(ClusterCa {
        cert_pem: ca_cert.pem(),
        key_pem: key.serialize_pem(),
    })
}

/// SHA-256 fingerprint (lowercase hex) of a CA certificate's DER bytes.
///
/// The enrollment token carries this so a joining node can verify the control
/// plane's CA out of band — defeating a malicious relay that tries to swap in
/// its own CA (ADR-020 WS-2.2).
pub fn ca_fingerprint_sha256(cert_pem: &str) -> Result<String, PkiError> {
    let der = pem_to_der(cert_pem, "CA certificate")?;
    let digest = Sha256::digest(&der);
    Ok(hex::encode(digest))
}

/// SHA-256 (lowercase hex) of a node's agent token: what the control plane
/// stores as `nodes.token_hash`.
pub fn agent_token_hash(agent_token: &str) -> String {
    hex::encode(Sha256::digest(agent_token.as_bytes()))
}

/// Proof that a worker joining outbound is a node the control plane already
/// knows (ADR 060): HMAC-SHA256, keyed by that node's agent token hash, over
/// the name, mesh public key and the join token of this one enrollment.
///
/// The worker holds its agent token; the control plane holds its hash. The
/// proof is bound to a single-use join token, so a control plane that is not
/// the one the worker belonged to learns nothing it could replay elsewhere,
/// unlike the token itself. Lowercase hex; `None` only if HMAC refused the
/// key, which it does not for any length.
pub fn rejoin_proof(
    agent_token_hash: &str,
    node_name: &str,
    wg_public_key: &str,
    join_token: &str,
) -> Option<String> {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(agent_token_hash.as_bytes()).ok()?;
    for part in [
        "temps-node-rejoin/v1",
        node_name.trim(),
        wg_public_key.trim(),
        join_token,
    ] {
        mac.update(part.as_bytes());
        // A separator no part contains, so the parts cannot run together.
        mac.update(&[0]);
    }
    Some(hex::encode(mac.finalize().into_bytes()))
}

/// The control plane's answer to a valid [`rejoin_proof`] (ADR 060):
/// HMAC-SHA256 keyed by the same agent token hash, over the proof. Only a
/// control plane holding that hash can compute it, so a worker that checks
/// it knows it is joining the plane it belongs to before it sends anything
/// that plane alone should see (its agent token). Lowercase hex.
pub fn rejoin_ack(agent_token_hash: &str, proof: &str) -> Option<String> {
    use hmac::Mac;
    Some(hex::encode(
        rejoin_ack_mac(agent_token_hash, proof)?
            .finalize()
            .into_bytes(),
    ))
}

/// Worker side of [`rejoin_ack`]: whether `ack` answers `proof` under the
/// hash of the agent token it holds, compared in constant time.
pub fn rejoin_ack_matches(agent_token_hash: &str, proof: &str, ack: &str) -> bool {
    use hmac::Mac;
    let (Some(mac), Ok(ack)) = (
        rejoin_ack_mac(agent_token_hash, proof),
        hex::decode(ack.trim()),
    ) else {
        return false;
    };
    mac.verify_slice(&ack).is_ok()
}

fn rejoin_ack_mac(agent_token_hash: &str, proof: &str) -> Option<hmac::Hmac<Sha256>> {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(agent_token_hash.as_bytes()).ok()?;
    for part in [
        "temps-node-rejoin-ack/v1",
        &proof.trim().to_ascii_lowercase(),
    ] {
        mac.update(part.as_bytes());
        mac.update(&[0]);
    }
    Some(mac)
}

/// Node side: generate a fresh keypair and a CSR. `common_name` is the subject
/// CN; `sans` are the Subject Alternative Names the leaf must be valid for —
/// rcgen auto-classifies each entry as an IP or DNS SAN. The control plane
/// connects to a worker by its IP address, so the node's IP MUST be in `sans`
/// or server-cert hostname verification fails (ADR-020 WS-2.1). The private key
/// never leaves the caller.
pub fn generate_node_keypair_csr(common_name: &str, sans: &[String]) -> Result<NodeCsr, PkiError> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| PkiError::KeyGen(e.to_string()))?;

    let mut params =
        CertificateParams::new(sans.to_vec()).map_err(|e| PkiError::CertBuild(e.to_string()))?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;

    let csr = params
        .serialize_request(&key)
        .map_err(|e| PkiError::CertBuild(e.to_string()))?;

    Ok(NodeCsr {
        key_pem: key.serialize_pem(),
        csr_pem: csr.pem().map_err(|e| PkiError::CertBuild(e.to_string()))?,
    })
}

/// A signed leaf certificate plus metadata the control plane records on the
/// node row for rotation/revocation tracking.
#[derive(Debug, Clone)]
pub struct SignedNodeCert {
    pub cert_pem: String,
    /// SHA-256 fingerprint of the leaf DER (stored as the node's pinned identity).
    pub fingerprint: String,
}

/// Control-plane side: sign a node's CSR with the cluster CA, producing a
/// client+server leaf certificate (the agent uses it as a TLS server cert and
/// the control plane trusts it as a client cert; both EKUs are set).
///
/// `allowed_sans` are the **server-authoritative** Subject Alternative Names the
/// leaf is constrained to — the node's registered `{IP, name}`. The worker's own
/// SANs in the CSR are discarded. This is a security boundary: every node pins
/// the same cluster CA, so a leaf the CA signs is trusted cluster-wide; without
/// constraining SANs, a compromised worker could request (and the CA would sign)
/// a cert valid for the control plane's or another node's identity, enabling
/// impersonation / mTLS MITM. (ADR-020 WS-2.1.)
pub fn sign_node_csr(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    csr_pem: &str,
    allowed_sans: &[String],
) -> Result<SignedNodeCert, PkiError> {
    // Reconstruct an issuer handle from the stored CA material.
    let ca_key = KeyPair::from_pem(ca_key_pem).map_err(|e| PkiError::PemParse {
        context: "CA key".into(),
        reason: e.to_string(),
    })?;

    let issuer = Issuer::from_ca_cert_pem(ca_cert_pem, ca_key).map_err(|e| PkiError::PemParse {
        context: "CA certificate".into(),
        reason: e.to_string(),
    })?;

    // Parse the CSR; constrain the leaf to client+server auth.
    let mut csr =
        CertificateSigningRequestParams::from_pem(csr_pem).map_err(|e| PkiError::PemParse {
            context: "CSR".into(),
            reason: e.to_string(),
        })?;
    csr.params.is_ca = IsCa::NoCa;
    csr.params.use_authority_key_identifier_extension = true;
    csr.params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    csr.params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];

    // Server-authoritative SANs: discard whatever the worker put in the CSR and
    // set the leaf's identity from the values the control plane registered for
    // this node. See the doc comment for the threat this closes.
    let mut sans = Vec::with_capacity(allowed_sans.len());
    for s in allowed_sans {
        sans.push(san_from_str(s)?);
    }
    csr.params.subject_alt_names = sans;

    let leaf = csr.signed_by(&issuer).map_err(|e| PkiError::CsrSign {
        reason: e.to_string(),
    })?;

    let cert_pem = leaf.pem();
    let fingerprint = {
        let der = pem_to_der(&cert_pem, "leaf certificate")?;
        hex::encode(Sha256::digest(&der))
    };

    Ok(SignedNodeCert {
        cert_pem,
        fingerprint,
    })
}

/// Decode the first PEM block's base64 body into DER bytes.
fn pem_to_der(pem: &str, context: &str) -> Result<Vec<u8>, PkiError> {
    use base64::{engine::general_purpose::STANDARD, Engine};

    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    if body.is_empty() {
        return Err(PkiError::PemParse {
            context: context.to_string(),
            reason: "no PEM body found".to_string(),
        });
    }
    STANDARD
        .decode(body.trim())
        .map_err(|e| PkiError::PemParse {
            context: context.to_string(),
            reason: e.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejoin_proof_is_bound_to_the_node_its_key_and_the_join_token() {
        let hash = agent_token_hash("agent-token");
        assert_eq!(hash.len(), 64);
        let proof = rejoin_proof(&hash, "edge-1", "key", "join-1").unwrap();
        assert_eq!(proof.len(), 64);
        assert_eq!(
            rejoin_proof(&hash, " edge-1 ", "key", "join-1").unwrap(),
            proof
        );
        for other in [
            rejoin_proof(&agent_token_hash("other"), "edge-1", "key", "join-1"),
            rejoin_proof(&hash, "edge-2", "key", "join-1"),
            rejoin_proof(&hash, "edge-1", "other-key", "join-1"),
            rejoin_proof(&hash, "edge-1", "key", "join-2"),
            // Parts cannot be shifted across the separator.
            rejoin_proof(&hash, "edge-1k", "ey", "join-1"),
        ] {
            assert_ne!(other.unwrap(), proof);
        }
    }

    #[test]
    fn only_the_holder_of_the_token_hash_can_acknowledge_a_rejoin() {
        let hash = agent_token_hash("agent-token");
        let proof = rejoin_proof(&hash, "edge-1", "key", "join-1").unwrap();
        let ack = rejoin_ack(&hash, &proof).unwrap();
        assert!(rejoin_ack_matches(&hash, &proof, &ack));
        assert!(rejoin_ack_matches(&hash, &proof, &ack.to_ascii_uppercase()));
        assert!(!rejoin_ack_matches(
            &agent_token_hash("other"),
            &proof,
            &ack
        ));
        let other_proof = rejoin_proof(&hash, "edge-1", "key", "join-2").unwrap();
        assert!(!rejoin_ack_matches(&hash, &other_proof, &ack));
        // The proof itself is no acknowledgement.
        assert!(!rejoin_ack_matches(&hash, &proof, &proof));
        assert!(!rejoin_ack_matches(&hash, &proof, "not hex"));
    }

    /// The key algorithm is Temps' choice, not whatever `rcgen` defaults to.
    #[test]
    fn the_cluster_ca_and_a_node_have_p256_keys() {
        let ca = generate_cluster_ca().unwrap();
        let node = generate_node_keypair_csr("worker-1", &["10.0.0.5".to_string()]).unwrap();
        let algorithms = [&ca.key_pem, &node.key_pem].map(|pem| {
            assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----"), "PKCS#8");
            KeyPair::from_pem(pem).unwrap().algorithm()
        });
        assert_eq!(algorithms, [&PKCS_ECDSA_P256_SHA256; 2]);
    }

    #[test]
    fn test_ca_generation_produces_pem() {
        let ca = generate_cluster_ca().expect("CA generation");
        assert!(ca.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(ca.key_pem.contains("BEGIN PRIVATE KEY"));
    }

    #[test]
    fn test_ca_fingerprint_is_stable_64_hex() {
        let ca = generate_cluster_ca().unwrap();
        let fp1 = ca_fingerprint_sha256(&ca.cert_pem).unwrap();
        let fp2 = ca_fingerprint_sha256(&ca.cert_pem).unwrap();
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 64);
        assert!(fp1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_node_csr_round_trip_signs_under_ca() {
        // Full enrollment round trip: CA -> node CSR -> CA signs -> leaf.
        let ca = generate_cluster_ca().unwrap();
        let node = generate_node_keypair_csr(
            "worker-1",
            &["10.0.0.5".to_string(), "worker-1".to_string()],
        )
        .unwrap();
        assert!(node.key_pem.contains("BEGIN PRIVATE KEY"));
        assert!(node.csr_pem.contains("CERTIFICATE REQUEST"));

        let signed = sign_node_csr(
            &ca.cert_pem,
            &ca.key_pem,
            &node.csr_pem,
            &["10.0.0.5".to_string(), "worker-1".to_string()],
        )
        .unwrap();
        assert!(signed.cert_pem.contains("BEGIN CERTIFICATE"));
        assert_eq!(signed.fingerprint.len(), 64);

        // The signed leaf must differ from the CA cert.
        assert_ne!(signed.cert_pem, ca.cert_pem);
    }

    #[test]
    fn test_sign_rejects_garbage_csr() {
        let ca = generate_cluster_ca().unwrap();
        let err = sign_node_csr(&ca.cert_pem, &ca.key_pem, "not a csr", &[]).unwrap_err();
        assert!(matches!(err, PkiError::PemParse { .. }));
    }

    #[test]
    fn the_reserved_control_plane_name_can_never_be_a_node_name() {
        // Longer than any node name registration has ever accepted, so no
        // worker leaf can carry it as a DNS SAN.
        assert!(CONTROL_PLANE_SERVER_NAME.len() > MAX_NODE_NAME_LEN);
        // Still a valid DNS name (every label <= 63), or rustls would refuse
        // to verify against it.
        assert!(CONTROL_PLANE_SERVER_NAME
            .split('.')
            .all(|label| !label.is_empty() && label.len() <= 63));
        assert!(rustls::pki_types::ServerName::try_from(CONTROL_PLANE_SERVER_NAME).is_ok());

        assert!(is_reserved_control_plane_name(CONTROL_PLANE_SERVER_NAME));
        assert!(is_reserved_control_plane_name(
            &CONTROL_PLANE_SERVER_NAME.to_uppercase()
        ));
        assert!(is_reserved_control_plane_name(&format!(
            " {CONTROL_PLANE_SERVER_NAME}. "
        )));
        assert!(!is_reserved_control_plane_name("temps-control-plane"));
        assert!(!is_reserved_control_plane_name("worker-1"));
        assert!(!is_reserved_control_plane_name(""));
    }

    /// A leaf from `ca` for `sans`, with its private key.
    fn leaf(ca: &ClusterCa, sans: &[String]) -> (String, String) {
        let csr = generate_node_keypair_csr("leaf", sans).unwrap();
        let signed = sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, sans).unwrap();
        (signed.cert_pem, csr.key_pem)
    }

    /// Run a TLS handshake in memory: a server presenting `cert_pem` (then the
    /// CA) with `key_pem`, and a client using `client` that connects to
    /// `address`, as the agent does when it calls `https://<mesh address>`.
    fn handshake(
        client: rustls::ClientConfig,
        ca: &ClusterCa,
        cert_pem: &str,
        key_pem: &str,
        address: std::net::IpAddr,
    ) -> Result<(), rustls::Error> {
        let server = crate::tls_provider::crypto_provider();
        handshake_with(server, client, ca, cert_pem, key_pem, address).map(|_| ())
    }

    /// [`handshake`] against a server on `provider`, returning the key
    /// exchange group the two ends agreed on.
    fn handshake_with(
        provider: Arc<rustls::crypto::CryptoProvider>,
        client: rustls::ClientConfig,
        ca: &ClusterCa,
        cert_pem: &str,
        key_pem: &str,
        address: std::net::IpAddr,
    ) -> Result<rustls::NamedGroup, rustls::Error> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

        let chain: Vec<CertificateDer<'static>> = [cert_pem, ca.cert_pem.as_str()]
            .iter()
            .flat_map(|pem| CertificateDer::pem_slice_iter(pem.as_bytes()))
            .collect::<Result<_, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
        let server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let mut server = rustls::ServerConnection::new(Arc::new(server_config)).unwrap();
        let mut client =
            rustls::ClientConnection::new(Arc::new(client), ServerName::IpAddress(address.into()))
                .unwrap();
        crate::tls_provider::testing::complete_handshake(&mut client, &mut server)
    }

    /// The provider of a node or control plane on a release from before
    /// `tls_provider`: classical key exchange only.
    #[allow(
        clippy::disallowed_methods,
        deprecated,
        reason = "ring is the stand-in for a release from before the switch: it has no ML-KEM"
    )]
    fn previous_release_provider() -> Arc<rustls::crypto::CryptoProvider> {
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

    #[test]
    fn a_node_and_the_control_plane_agree_on_the_hybrid_key_exchange() {
        let ca = generate_cluster_ca().unwrap();
        let address: std::net::IpAddr = "10.201.0.1".parse().unwrap();
        let (cert, key) = leaf(&ca, &control_plane_node_api_sans(address));
        let client = control_plane_client_config(ca.cert_pem.as_bytes()).unwrap();
        let group = handshake_with(
            crate::tls_provider::crypto_provider(),
            client,
            &ca,
            &cert,
            &key,
            address,
        )
        .unwrap();
        assert_eq!(group, rustls::NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn an_upgraded_node_still_reaches_a_control_plane_on_the_previous_release() {
        let ca = generate_cluster_ca().unwrap();
        let address: std::net::IpAddr = "10.201.0.1".parse().unwrap();
        let (cert, key) = leaf(&ca, &control_plane_node_api_sans(address));
        let client = control_plane_client_config(ca.cert_pem.as_bytes()).unwrap();
        let group = handshake_with(
            previous_release_provider(),
            client,
            &ca,
            &cert,
            &key,
            address,
        )
        .expect("a classical-only control plane is not refused");
        assert_eq!(group, rustls::NamedGroup::X25519);
    }

    #[test]
    fn nodes_verify_the_control_plane_by_its_reserved_name_not_its_address() {
        let ca = generate_cluster_ca().unwrap();
        let mesh_address: std::net::IpAddr = "10.201.0.1".parse().unwrap();
        let client = || control_plane_client_config(ca.cert_pem.as_bytes()).unwrap();

        // The control plane's node API leaf carries the reserved name (and
        // the address, for nodes enrolled before the name existed).
        let (cert, key) = leaf(&ca, &control_plane_node_api_sans(mesh_address));
        handshake(client(), &ca, &cert, &key, mesh_address)
            .expect("the control plane's leaf verifies");

        // A worker leaf the same CA signed for the control plane's mesh
        // address -- a worker that registered with it before the mesh existed
        // -- is refused: the address is not what is verified.
        let (cert, key) = leaf(&ca, &["10.201.0.1".to_string(), "worker-7".to_string()]);
        let error = handshake(client(), &ca, &cert, &key, mesh_address).unwrap_err();
        assert!(
            matches!(error, rustls::Error::InvalidCertificate(_)),
            "{error:?}"
        );

        // The reserved name signed by another cluster's CA is refused too.
        let other = generate_cluster_ca().unwrap();
        let (cert, key) = leaf(&other, &control_plane_node_api_sans(mesh_address));
        let error = handshake(client(), &other, &cert, &key, mesh_address).unwrap_err();
        assert!(
            matches!(error, rustls::Error::InvalidCertificate(_)),
            "{error:?}"
        );
    }

    #[test]
    fn an_unpinned_old_control_plane_requires_a_control_plane_first_upgrade() {
        let ca = generate_cluster_ca().unwrap();
        let address = "10.201.0.1".parse().unwrap();
        let (cert, key) = leaf(&ca, &["10.201.0.1".into()]);
        let client = control_plane_client_config(ca.cert_pem.as_bytes()).unwrap();
        let error = handshake(client, &ca, &cert, &key, address).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("upgrade and restart the control plane"),
            "{error}"
        );
    }

    #[test]
    fn an_independent_legacy_pin_allows_worker_first_upgrades_but_not_same_ip_workers() {
        let ca = generate_cluster_ca().unwrap();
        let address = "10.201.0.1".parse().unwrap();
        let (legacy_cert, legacy_key) = leaf(&ca, &["10.201.0.1".into()]);
        let client = || {
            control_plane_client_config_with_legacy_pin(
                ca.cert_pem.as_bytes(),
                legacy_cert.as_bytes(),
            )
            .unwrap()
        };
        handshake(client(), &ca, &legacy_cert, &legacy_key, address).unwrap();
        let (worker_cert, worker_key) = leaf(&ca, &["10.201.0.1".into()]);
        assert!(handshake(client(), &ca, &worker_cert, &worker_key, address).is_err());
        let (new_cert, new_key) = leaf(&ca, &control_plane_node_api_sans(address));
        handshake(client(), &ca, &new_cert, &new_key, address).unwrap();
        assert!(handshake(
            client(),
            &ca,
            &legacy_cert,
            &legacy_key,
            "10.201.0.2".parse().unwrap()
        )
        .is_err());
        // A pin must not bypass trust-chain verification.
        let other = generate_cluster_ca().unwrap();
        let untrusted_client = control_plane_client_config_with_legacy_pin(
            other.cert_pem.as_bytes(),
            legacy_cert.as_bytes(),
        )
        .unwrap();
        assert!(handshake(untrusted_client, &ca, &legacy_cert, &legacy_key, address).is_err());
    }

    #[test]
    fn the_control_plane_client_config_needs_a_certificate() {
        assert!(matches!(
            control_plane_client_config(b"not a certificate"),
            Err(PkiError::PemParse { .. })
        ));
        assert!(matches!(
            control_plane_client_config(b""),
            Err(PkiError::PemParse { .. })
        ));
        assert!(matches!(
            control_plane_client_config_from_der(b"not DER"),
            Err(PkiError::TlsConfig { .. })
        ));
        let ca = generate_cluster_ca().unwrap();
        let der = pem_to_der(&ca.cert_pem, "CA").unwrap();
        assert!(control_plane_client_config_from_der(&der).is_ok());
    }

    /// [`handshake`] against a server that, like the agent, requires a client
    /// certificate chaining to `ca`.
    fn mutual_handshake(
        client: rustls::ClientConfig,
        ca: &ClusterCa,
        cert_pem: &str,
        key_pem: &str,
        dialed: std::net::IpAddr,
    ) -> Result<(), rustls::Error> {
        let server = crate::tls_provider::crypto_provider();
        mutual_handshake_with(server, client, ca, cert_pem, key_pem, dialed).map(|_| ())
    }

    /// [`mutual_handshake`] against an agent on `provider`, returning the key
    /// exchange group the two ends agreed on.
    fn mutual_handshake_with(
        provider: Arc<rustls::crypto::CryptoProvider>,
        client: rustls::ClientConfig,
        ca: &ClusterCa,
        cert_pem: &str,
        key_pem: &str,
        dialed: std::net::IpAddr,
    ) -> Result<rustls::NamedGroup, rustls::Error> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};

        let chain: Vec<CertificateDer<'static>> = [cert_pem, ca.cert_pem.as_str()]
            .iter()
            .flat_map(|pem| CertificateDer::pem_slice_iter(pem.as_bytes()))
            .collect::<Result<_, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        for root in CertificateDer::pem_slice_iter(ca.cert_pem.as_bytes()) {
            roots.add(root.unwrap()).unwrap();
        }
        let client_verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        )
        .build()
        .unwrap();
        let server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(chain, key)
            .unwrap();
        let mut server = rustls::ServerConnection::new(Arc::new(server_config)).unwrap();
        let mut client =
            rustls::ClientConnection::new(Arc::new(client), ServerName::IpAddress(dialed.into()))
                .unwrap();
        crate::tls_provider::testing::complete_handshake(&mut client, &mut server)
    }

    #[test]
    fn the_control_plane_and_a_node_agent_agree_on_the_hybrid_key_exchange() {
        let ca = generate_cluster_ca().unwrap();
        let mesh: std::net::IpAddr = "10.201.0.5".parse().unwrap();
        let (cert, key) = leaf(&ca, &["worker-1".into(), "203.0.113.10".into()]);
        let client =
            node_agent_client_config(&control_plane_identity(&ca), &ca.cert_pem, "worker-1")
                .unwrap();
        let group = mutual_handshake_with(
            crate::tls_provider::crypto_provider(),
            client,
            &ca,
            &cert,
            &key,
            mesh,
        )
        .unwrap();
        assert_eq!(group, rustls::NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn an_upgraded_control_plane_still_reaches_a_node_agent_on_the_previous_release() {
        let ca = generate_cluster_ca().unwrap();
        let mesh: std::net::IpAddr = "10.201.0.5".parse().unwrap();
        let (cert, key) = leaf(&ca, &["worker-1".into(), "203.0.113.10".into()]);
        let client =
            node_agent_client_config(&control_plane_identity(&ca), &ca.cert_pem, "worker-1")
                .unwrap();
        let group =
            mutual_handshake_with(previous_release_provider(), client, &ca, &cert, &key, mesh)
                .expect("a classical-only agent is not refused, and client auth still works");
        assert_eq!(group, rustls::NamedGroup::X25519);
    }

    /// The control plane's client identity, as `cluster_ca::cp_client_identity`
    /// builds it: certificate followed by key.
    fn control_plane_identity(ca: &ClusterCa) -> String {
        let (cert, key) = leaf(ca, &[]);
        format!("{cert}\n{key}")
    }

    #[test]
    fn a_node_agent_dialed_on_its_mesh_address_is_verified_for_its_registered_host() {
        let ca = generate_cluster_ca().unwrap();
        let identity = control_plane_identity(&ca);
        let mesh: std::net::IpAddr = "10.201.0.5".parse().unwrap();
        // The agent's leaf names what it registered with, not its mesh address.
        let (cert, key) = leaf(&ca, &["worker-1".into(), "203.0.113.10".into()]);
        let client = |name: &str| node_agent_client_config(&identity, &ca.cert_pem, name).unwrap();

        mutual_handshake(client("203.0.113.10"), &ca, &cert, &key, mesh)
            .expect("the registered address is what is verified");
        mutual_handshake(client("worker-1"), &ca, &cert, &key, mesh)
            .expect("a registered DNS name verifies too");

        let error = mutual_handshake(client("198.51.100.20"), &ca, &cert, &key, mesh).unwrap_err();
        assert!(
            matches!(error, rustls::Error::InvalidCertificate(_)),
            "another node's address must not verify: {error:?}"
        );
    }

    #[test]
    fn the_pinned_name_does_not_relax_chain_or_client_auth() {
        let ca = generate_cluster_ca().unwrap();
        let mesh: std::net::IpAddr = "10.201.0.5".parse().unwrap();
        // A leaf for the right name from another CA is refused.
        let other = generate_cluster_ca().unwrap();
        let (cert, key) = leaf(&other, &["203.0.113.10".into()]);
        let client =
            node_agent_client_config(&control_plane_identity(&ca), &ca.cert_pem, "203.0.113.10")
                .unwrap();
        let error = mutual_handshake(client, &other, &cert, &key, mesh).unwrap_err();
        assert!(
            matches!(error, rustls::Error::InvalidCertificate(_)),
            "{error:?}"
        );

        // A client identity from another CA is refused by the agent.
        let (cert, key) = leaf(&ca, &["203.0.113.10".into()]);
        let client = node_agent_client_config(
            &control_plane_identity(&other),
            &ca.cert_pem,
            "203.0.113.10",
        )
        .unwrap();
        assert!(mutual_handshake(client, &ca, &cert, &key, mesh).is_err());
    }

    #[test]
    fn the_node_agent_client_config_needs_a_ca_an_identity_and_a_name() {
        let ca = generate_cluster_ca().unwrap();
        let identity = control_plane_identity(&ca);
        assert!(matches!(
            node_agent_client_config(&identity, "not a certificate", "203.0.113.10"),
            Err(PkiError::PemParse { .. })
        ));
        assert!(matches!(
            node_agent_client_config(&ca.cert_pem, &ca.cert_pem, "203.0.113.10"),
            Err(PkiError::PemParse { .. })
        ));
        assert!(matches!(
            node_agent_client_config(&identity, &ca.cert_pem, "not a name!"),
            Err(PkiError::TlsConfig { .. })
        ));
    }

    #[test]
    fn test_sign_overwrites_worker_supplied_sans() {
        // Security boundary (ADR-020 WS-2.1): a worker crafts a CSR claiming a
        // rogue identity (the control plane's name + a wildcard). The CA must
        // sign the leaf with ONLY the server-authoritative SANs and drop the
        // worker's — otherwise the leaf would be trusted cluster-wide for an
        // identity the worker doesn't own.
        let ca = generate_cluster_ca().unwrap();
        let rogue = generate_node_keypair_csr(
            "worker-evil",
            &[
                "rogue-control-plane.invalid".to_string(),
                "wildcard-attacker.invalid".to_string(),
            ],
        )
        .unwrap();

        let signed = sign_node_csr(
            &ca.cert_pem,
            &ca.key_pem,
            &rogue.csr_pem,
            &["10.9.9.9".to_string(), "good-worker".to_string()],
        )
        .unwrap();

        let der = pem_to_der(&signed.cert_pem, "leaf").unwrap();
        let contains = |needle: &[u8]| der.windows(needle.len()).any(|w| w == needle);
        // The worker's rogue DNS SANs must NOT survive into the signed leaf.
        assert!(
            !contains(b"rogue-control-plane.invalid"),
            "worker-supplied rogue SAN leaked into the signed certificate"
        );
        assert!(
            !contains(b"wildcard-attacker.invalid"),
            "worker-supplied rogue SAN leaked into the signed certificate"
        );
        // The server-authoritative DNS SAN must be present.
        assert!(
            contains(b"good-worker"),
            "server-authoritative SAN missing from the signed certificate"
        );
    }
}
