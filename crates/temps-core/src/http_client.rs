// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Outbound HTTP clients that share one TLS configuration.
//!
//! `reqwest` builds a TLS configuration for every client: it reads the
//! system's certificate store from disk, parses every root in it and keeps
//! its own copy, over 100 KB per client. Temps keeps dozens of clients alive
//! (one per service, provider and integration), so the copies added up to
//! several megabytes, and a client built per request parsed the store again
//! each time. Clients built here share one configuration.
//!
//! The configuration is built again, reading the store afresh, for the first
//! client built once it is [`REFRESH_AFTER`] old, so a CA the operator adds
//! to the system store reaches new clients without a restart. A client keeps
//! the configuration it was built with.
//!
//! The configuration trusts what a default `reqwest` client trusts: the
//! system's certificate store (so an operator's private CA keeps working) and
//! the bundled public roots, over TLS 1.2 and 1.3, offering HTTP/2 and
//! HTTP/1.1.
//!
//! A shared configuration replaces every TLS option of the builder, so a
//! client that sets one (`add_root_certificate`, `danger_accept_invalid_certs`,
//! `min_tls_version`, `identity`, `http1_only`, ...) is built with
//! `reqwest::Client::builder()` instead. The same holds for a helper that
//! takes a builder and narrows its trust: it must replace the configuration
//! with `use_preconfigured_tls`, since a TLS option would be ignored.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};
use tracing::{debug, warn};

/// A client builder whose TLS configuration is shared with every other client
/// built here. Falls back to a builder with its own configuration if the
/// shared one cannot be built.
pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    match tls_config() {
        Some(config) => builder.use_preconfigured_tls(ClientConfig::clone(&config)),
        None => builder,
    }
}

/// A client with default settings and the shared TLS configuration, the
/// equivalent of `reqwest::Client::new()`.
pub fn client() -> reqwest::Client {
    match client_builder().build() {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "Could not build an HTTP client with the shared TLS configuration; using one with its own");
            reqwest::Client::new()
        }
    }
}

/// How long one configuration serves new clients before the system's
/// certificate store is read again.
pub const REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);

/// A configuration and when it was built.
struct Shared {
    built: Instant,
    config: Option<Arc<ClientConfig>>,
}

fn tls_config() -> Option<Arc<ClientConfig>> {
    static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
    current_config(&SHARED, Instant::now(), build_tls_config)
}

/// The configuration in `shared`, built again with `build` when there is none
/// yet or it is [`REFRESH_AFTER`] old at `now`. Client builders are not on a
/// hot path, and a rebuild holds the lock for one read of the store.
fn current_config(
    shared: &Mutex<Option<Shared>>,
    now: Instant,
    build: impl FnOnce() -> Option<ClientConfig>,
) -> Option<Arc<ClientConfig>> {
    // A panic elsewhere cannot leave a half-written `Shared`: it is replaced
    // in one assignment.
    let mut shared = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(current) = shared.as_ref() {
        if now.saturating_duration_since(current.built) < REFRESH_AFTER {
            return current.config.clone();
        }
    }
    let config = build().map(Arc::new);
    *shared = Some(Shared {
        built: now,
        config: config.clone(),
    });
    config
}

fn build_tls_config() -> Option<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        debug!(%error, "Skipping part of the system certificate store");
    }
    let (added, ignored) = roots.add_parsable_certificates(native.certs);
    debug!(
        system_roots = added,
        unparsable = ignored,
        total = roots.len(),
        "Built the shared TLS configuration for outbound HTTP"
    );

    // The provider reqwest itself would use: the process default when one is
    // installed, otherwise ring.
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let mut config = match ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
    {
        Ok(builder) => builder.with_root_certificates(roots).with_no_client_auth(),
        Err(error) => {
            warn!(%error, "The TLS provider rejected its default protocol versions; HTTP clients will build their own TLS configuration");
            return None;
        }
    };
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Some(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_client_gets_the_same_configuration() {
        let first = tls_config().unwrap();
        let second = tls_config().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    /// New clients share one configuration until it is old, then get one
    /// built from the store as it is now.
    #[test]
    fn the_configuration_is_built_again_once_it_is_old() {
        let shared = Mutex::new(None);
        let builds = std::cell::Cell::new(0);
        let build = || {
            builds.set(builds.get() + 1);
            build_tls_config()
        };
        let start = Instant::now();

        let first = current_config(&shared, start, build).unwrap();
        let later = start + REFRESH_AFTER - Duration::from_secs(1);
        let second = current_config(&shared, later, build).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(builds.get(), 1);

        let old = start + REFRESH_AFTER;
        let refreshed = current_config(&shared, old, build).unwrap();
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert_eq!(builds.get(), 2);
        let after = current_config(&shared, old + Duration::from_secs(1), build).unwrap();
        assert!(Arc::ptr_eq(&refreshed, &after));
        assert_eq!(builds.get(), 2);
    }

    #[test]
    fn the_configuration_matches_a_default_reqwest_client() {
        let config = tls_config().unwrap();
        assert_eq!(
            config.alpn_protocols,
            [b"h2".to_vec(), b"http/1.1".to_vec()]
        );
        assert!(config.enable_sni);
        // The bundled public roots alone are over a hundred.
        let bundled = webpki_roots::TLS_SERVER_ROOTS.len();
        assert!(bundled > 100);
    }

    #[test]
    fn clients_build() {
        client_builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        client();
    }

    /// Certificates are still verified: a server whose certificate chains to
    /// no trusted root is refused.
    #[tokio::test]
    async fn a_certificate_from_an_unknown_issuer_is_refused() {
        use std::io::Read;

        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key =
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let connection = rustls::ServerConnection::new(Arc::new(server_config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            // Drives the handshake until the client gives up on it.
            let _ = stream.read(&mut [0u8; 64]);
        });

        let error = client_builder()
            // A developer's HTTPS_PROXY must not take the request elsewhere.
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap()
            .get(format!("https://localhost:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains("UnknownIssuer"), "{error:?}");
        server.join().unwrap();
    }
}
