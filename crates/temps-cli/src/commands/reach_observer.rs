// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps reach-observer`: run the reachability observer (#2003).
//!
//! The observer tells Temps instances whether the internet reaches them on
//! ports 80 and 443 by connecting back to the address each request came
//! from. It must see that address as the TCP peer, so it is exposed
//! directly, never behind a reverse proxy or CDN, and serves TLS itself.
//! Instances point at it under Settings → Public reachability, or with
//! `PUT /api/system/public-reach/observer`.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use temps_public_reach::observer::{serve, Observer, ObserverConfig};
use tracing::info;

#[derive(Args, Debug)]
pub struct ReachObserverCommand {
    /// Address and port to listen on
    #[arg(long, default_value = "0.0.0.0:8443")]
    pub listen: SocketAddr,

    /// PEM certificate chain to serve TLS with
    #[arg(long, requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,

    /// PEM private key for `--tls-cert`
    #[arg(long, requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,

    /// Serve plain HTTP. Instances require an https observer URL, so this is
    /// only for running the observer behind nothing while testing it.
    #[arg(long, conflicts_with_all = ["tls_cert", "tls_key"])]
    pub plain_http: bool,

    /// A public address of this machine, never measured (repeat for each).
    /// The address a request arrives on is always excluded.
    #[arg(long = "own-address")]
    pub own_addresses: Vec<IpAddr>,

    /// Measurements running at once, across all callers
    #[arg(long, default_value_t = 32)]
    pub max_in_flight: usize,
}

impl ReachObserverCommand {
    fn tls_acceptor(&self) -> anyhow::Result<Option<tokio_rustls::TlsAcceptor>> {
        let (Some(cert_path), Some(key_path)) = (&self.tls_cert, &self.tls_key) else {
            if self.plain_http {
                return Ok(None);
            }
            anyhow::bail!(
                "The observer serves TLS: pass --tls-cert and --tls-key (PEM), or --plain-http \
                 to test it without TLS"
            );
        };
        let cert_pem = std::fs::read(cert_path).map_err(|error| {
            anyhow::anyhow!("Cannot read --tls-cert {}: {error}", cert_path.display())
        })?;
        let key_pem = std::fs::read(key_path).map_err(|error| {
            anyhow::anyhow!("Cannot read --tls-key {}: {error}", key_path.display())
        })?;
        let certs = rustls_pemfile::certs(&mut cert_pem.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                anyhow::anyhow!("Invalid PEM in --tls-cert {}: {error}", cert_path.display())
            })?;
        if certs.is_empty() {
            anyhow::bail!("--tls-cert {} holds no certificate", cert_path.display());
        }
        let key = rustls_pemfile::private_key(&mut key_pem.as_slice())
            .map_err(|error| {
                anyhow::anyhow!("Invalid PEM in --tls-key {}: {error}", key_path.display())
            })?
            .ok_or_else(|| {
                anyhow::anyhow!("--tls-key {} holds no private key", key_path.display())
            })?;
        let config = rustls::ServerConfig::builder_with_provider(
            temps_core::tls_provider::crypto_provider(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|error| anyhow::anyhow!("TLS configuration failed: {error}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| {
            anyhow::anyhow!(
                "--tls-cert {} and --tls-key {} do not form a usable identity: {error}",
                cert_path.display(),
                key_path.display()
            )
        })?;
        Ok(Some(tokio_rustls::TlsAcceptor::from(Arc::new(config))))
    }

    pub fn execute(self) -> anyhow::Result<()> {
        let tls = self.tls_acceptor()?;
        let observer = Observer::new(ObserverConfig {
            own_addresses: self.own_addresses.clone(),
            max_in_flight: self.max_in_flight,
            ..ObserverConfig::default()
        });
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|error| anyhow::anyhow!("Cannot start the async runtime: {error}"))?;
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind(self.listen)
                .await
                .map_err(|error| anyhow::anyhow!("Cannot listen on {}: {error}", self.listen))?;
            info!(
                listen = %self.listen,
                tls = tls.is_some(),
                "Reachability observer listening"
            );
            serve(listener, observer, tls).await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        command: ReachObserverCommand,
    }

    #[test]
    fn tls_is_required_unless_plain_http_is_explicit() {
        let cli = Cli::try_parse_from(["temps"]).unwrap();
        let error = cli
            .command
            .tls_acceptor()
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("--tls-cert"), "{error}");

        let cli = Cli::try_parse_from(["temps", "--plain-http"]).unwrap();
        assert!(cli.command.tls_acceptor().unwrap().is_none());

        assert!(Cli::try_parse_from(["temps", "--tls-cert", "a.pem"]).is_err());
        assert!(Cli::try_parse_from([
            "temps",
            "--plain-http",
            "--tls-cert",
            "a",
            "--tls-key",
            "b"
        ])
        .is_err());
    }

    #[test]
    fn a_missing_certificate_file_names_the_path() {
        let cli = Cli::try_parse_from([
            "temps",
            "--tls-cert",
            "/nonexistent/observer-cert.pem",
            "--tls-key",
            "/nonexistent/observer-key.pem",
        ])
        .unwrap();
        let error = cli
            .command
            .tls_acceptor()
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("/nonexistent/observer-cert.pem"), "{error}");
    }
}
