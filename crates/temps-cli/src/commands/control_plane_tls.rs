// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Explaining a control-plane certificate `temps join` refuses.
//!
//! The node's HTTPS client verifies the control plane with rustls, which
//! refuses a certificate marked as a CA (`basicConstraints CA:TRUE`) when a
//! server presents it as its own, even if this machine trusts it. OpenSSL
//! accepts that, and `openssl req -x509` marks a self-signed certificate as a
//! CA by default, so a control plane set up that way used to be joinable and
//! now fails with only `CaUsedAsEndEntity` deep in the error. The fix is on
//! the control plane's side, and the message says which.

/// What is wrong when the control plane serves a CA certificate, and what
/// fixes it.
pub const CA_AS_SERVER_CERTIFICATE: &str = "The control plane's TLS certificate is a CA \
certificate (basicConstraints CA:TRUE), which this node refuses as a server's own certificate, \
even when it trusts it. Serve a leaf certificate instead: one signed by that CA, or a \
self-signed one marked as a leaf, for example `openssl req -x509 ... -addext \
basicConstraints=critical,CA:FALSE -addext extendedKeyUsage=serverAuth`. Then re-run \
`temps join`.";

/// The explanation for a request error whose cause is a control-plane
/// certificate the operator has to replace, if it is one.
pub fn refused_certificate_hint(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    let mut current = Some(error);
    while let Some(error) = current {
        // rustls reports it as `CertificateError::Other` wrapping webpki's
        // error, so the variant is only reachable by its name.
        if format!("{error:?}").contains("CaUsedAsEndEntity") {
            return Some(CA_AS_SERVER_CERTIFICATE);
        }
        current = error.source();
    }
    None
}

/// `error` from a request to the control plane at `url`, explained when
/// [`refused_certificate_hint`] knows the cause, as it was otherwise.
pub fn control_plane_request_error(url: &str, error: reqwest::Error) -> anyhow::Error {
    match refused_certificate_hint(&error) {
        Some(hint) => anyhow::anyhow!("{hint}\n\nThe request to {url} failed: {}", chain(&error)),
        None => anyhow::Error::new(error),
    }
}

/// `error` and its causes on one line.
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut current = error.source();
    while let Some(error) = current {
        parts.push(error.to_string());
        current = error.source();
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A TLS server on loopback presenting `certificate`, answering nothing
    /// after the handshake.
    async fn serve(certificate: &rcgen::Certificate, key: &rcgen::KeyPair) -> std::net::SocketAddr {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _ = acceptor.accept(stream).await;
                });
            }
        });
        address
    }

    fn params(is_ca: rcgen::IsCa) -> rcgen::CertificateParams {
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.is_ca = is_ca;
        params
    }

    async fn request(
        address: std::net::SocketAddr,
        trusted: &rcgen::Certificate,
    ) -> reqwest::Error {
        let client = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_der(trusted.der()).unwrap())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        client
            .get(format!("https://localhost:{}/", address.port()))
            .send()
            .await
            .expect_err("the server answers no HTTP")
    }

    /// The certificate `openssl req -x509` makes by default: self-signed and
    /// a CA. Trusted, it is still refused, and the error says how to fix it.
    #[tokio::test]
    async fn a_trusted_ca_certificate_served_as_the_servers_own_is_explained() {
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = params(rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained))
            .self_signed(&key)
            .unwrap();
        let address = serve(&certificate, &key).await;
        let error = request(address, &certificate).await;
        assert_eq!(
            refused_certificate_hint(&error),
            Some(CA_AS_SERVER_CERTIFICATE),
            "{error:?}"
        );
        let explained = control_plane_request_error("https://localhost/api", error).to_string();
        assert!(
            explained.starts_with(CA_AS_SERVER_CERTIFICATE),
            "{explained}"
        );
        assert!(explained.contains("The request to https://localhost/api failed"));
        assert!(explained.contains("CaUsedAsEndEntity"), "{explained}");
    }

    /// What the fix suggests: the same self-signed certificate marked as a
    /// leaf, trusted directly, passes verification.
    #[tokio::test]
    async fn a_trusted_self_signed_leaf_is_accepted() {
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = params(rcgen::IsCa::ExplicitNoCa).self_signed(&key).unwrap();
        let address = serve(&certificate, &key).await;
        let error = request(address, &certificate).await;
        assert_eq!(refused_certificate_hint(&error), None, "{error:?}");
        assert!(
            !format!("{error:?}").contains("InvalidCertificate"),
            "{error:?}"
        );
    }

    /// A leaf signed by that CA passes verification; whatever fails after
    /// the handshake is left as it was.
    #[tokio::test]
    async fn a_leaf_signed_by_the_trusted_ca_is_not_explained_away() {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca = params(rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained))
            .self_signed(&ca_key)
            .unwrap();
        let issuer = rcgen::Issuer::new(
            params(rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained)),
            &ca_key,
        );
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = params(rcgen::IsCa::ExplicitNoCa)
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let address = serve(&leaf, &leaf_key).await;
        let error = request(address, &ca).await;
        assert_eq!(refused_certificate_hint(&error), None, "{error:?}");
        assert!(
            !format!("{error:?}").contains("InvalidCertificate"),
            "{error:?}"
        );
    }
}
