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
        if rustls_error(error).is_some_and(is_ca_used_as_end_entity) {
            return Some(CA_AS_SERVER_CERTIFICATE);
        }
        current = error.source();
    }
    None
}

/// The rustls error `error` is, or wraps. A TLS failure reaches reqwest
/// inside one or more `io::Error`s, whose `source()` skips the error each
/// wraps, so they are unwrapped here.
fn rustls_error<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    let mut current: &(dyn std::error::Error + 'static) = error;
    loop {
        if let Some(rustls) = current.downcast_ref::<rustls::Error>() {
            return Some(rustls);
        }
        let inner = current.downcast_ref::<std::io::Error>()?.get_ref()?;
        current = inner;
    }
}

/// Whether rustls refused a CA certificate presented as the server's own.
/// webpki's error reaches rustls as `CertificateError::Other`, whose only
/// public face is its `Debug`; that holds the certificate error alone,
/// never the request's URL.
fn is_ca_used_as_end_entity(error: &rustls::Error) -> bool {
    matches!(
        error,
        rustls::Error::InvalidCertificate(rustls::CertificateError::Other(other))
            if format!("{other:?}").contains("CaUsedAsEndEntity")
    )
}

/// `error` from a request to the control plane at `url`, explained when
/// [`refused_certificate_hint`] knows the cause, as it was otherwise. The
/// explanation names `url` without any credentials it carries.
pub fn control_plane_request_error(url: &str, error: reqwest::Error) -> anyhow::Error {
    match refused_certificate_hint(&error) {
        Some(hint) => anyhow::anyhow!(
            "{hint}\n\nThe request to {} failed: {}",
            without_credentials(url),
            chain(&error.without_url())
        ),
        None => anyhow::Error::new(error),
    }
}

/// `url` with any user name and password removed.
fn without_credentials(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Err(_) => "the control plane".to_string(),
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

    /// A TLS server on loopback presenting `certificate`, answering every
    /// request with `204 No Content` once the handshake succeeds.
    async fn serve(certificate: &rcgen::Certificate, key: &rcgen::KeyPair) -> std::net::SocketAddr {
        let provider = temps_core::tls_provider::crypto_provider();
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
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match tls.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = tls.shutdown().await;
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
    ) -> Result<reqwest::Response, reqwest::Error> {
        request_path(address, trusted, "/").await
    }

    async fn request_path(
        address: std::net::SocketAddr,
        trusted: &rcgen::Certificate,
        path: &str,
    ) -> Result<reqwest::Response, reqwest::Error> {
        // The requests stay on loopback whatever proxy the environment sets.
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_der(trusted.der()).unwrap())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        client
            .get(format!("https://localhost:{}{path}", address.port()))
            .send()
            .await
    }

    /// The certificate `openssl req -x509` makes by default: self-signed and
    /// a CA. Trusted, it is still refused, and the error says how to fix it.
    #[tokio::test]
    async fn a_trusted_ca_certificate_served_as_the_servers_own_is_explained() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let certificate = params(rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained))
            .self_signed(&key)
            .unwrap();
        let address = serve(&certificate, &key).await;
        let error = request(address, &certificate)
            .await
            .expect_err("refused at the handshake");
        assert_eq!(
            refused_certificate_hint(&error),
            Some(CA_AS_SERVER_CERTIFICATE),
            "{error:?}"
        );
        let explained =
            control_plane_request_error("https://node:secret@localhost/api", error).to_string();
        assert!(
            explained.starts_with(CA_AS_SERVER_CERTIFICATE),
            "{explained}"
        );
        assert!(explained.contains("The request to https://localhost/api failed"));
        assert!(explained.contains("CaUsedAsEndEntity"), "{explained}");
        assert!(
            !explained.contains("secret") && !explained.contains("node@"),
            "{explained}"
        );
    }

    /// What the fix suggests: the same self-signed certificate marked as a
    /// leaf, trusted directly, is accepted and the request goes through.
    #[tokio::test]
    async fn a_trusted_self_signed_leaf_is_accepted() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let certificate = params(rcgen::IsCa::ExplicitNoCa).self_signed(&key).unwrap();
        let address = serve(&certificate, &key).await;
        let response = request(address, &certificate)
            .await
            .expect("the leaf is accepted");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    }

    /// A leaf signed by the trusted CA is accepted, and an error that is not
    /// about the certificate gets no explanation.
    #[tokio::test]
    async fn a_leaf_signed_by_the_trusted_ca_is_accepted_and_other_errors_are_left_alone() {
        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let ca = params(rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained))
            .self_signed(&ca_key)
            .unwrap();
        let issuer = rcgen::Issuer::new(
            params(rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained)),
            &ca_key,
        );
        let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let leaf = params(rcgen::IsCa::ExplicitNoCa)
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        let address = serve(&leaf, &leaf_key).await;
        let response = request(address, &ca)
            .await
            .expect("the CA-signed leaf is accepted");
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

        // Nothing listens on the port any more: a plain connection error,
        // not explained even though its URL names the certificate error.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let error = request_path(address, &ca, "/CaUsedAsEndEntity")
            .await
            .expect_err("nothing listens");
        assert_eq!(refused_certificate_hint(&error), None, "{error:?}");
        let unexplained = control_plane_request_error("https://localhost/api", error);
        assert!(unexplained.downcast_ref::<reqwest::Error>().is_some());
    }
}
