// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use instant_acme::{
    Account, AccountCredentials, AuthorizationState, AuthorizationStatus,
    ChallengeType as AcmeChallengeType, HttpClient, Identifier, NewAccount, NewOrder, Order,
    OrderStatus,
};
use rcgen::{
    CertificateParams, CertificateSigningRequest, DistinguishedName, KeyPair,
    PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384,
};
use serde_json;
use std::sync::Arc;
use temps_config::CertificateKeyAlgorithm;
use temps_core::UtcDateTime;
use tracing::{debug, error, info};

use super::errors::ProviderError;
use super::models::*;
use super::repository::CertificateRepository;

/// Build an `instant-acme`-compatible hyper+hyper-rustls HTTP client that trusts
/// the given PEM CA bundle in addition to the system roots.
///
/// This is the injection point for test CAs (e.g. Pebble's self-signed cert) and
/// for corporate internal ACME servers. A future ACME request timeout would also
/// live here (e.g. `HyperClient::builder(...).connection_verbose(true).pool_idle_timeout(...)`).
///
/// The function returns `Err` only when the PEM data cannot be parsed or the
/// connector cannot be built — both are configuration errors, not network errors.
///
/// instant-acme 0.8.5's client injects a `User-Agent: instant-acme/<ver>` header
/// on every request it builds, so Pebble's RFC 8555 §6.1 User-Agent requirement
/// is satisfied without any extra wrapper here.
/// Test-only re-export of `build_http_client_with_ca` so integration tests in
/// `domain_service.rs` can verify the underlying hyper client directly.
#[cfg(test)]
pub fn build_http_client_for_test(ca_pem: &[u8]) -> Result<Box<dyn HttpClient>, ProviderError> {
    build_http_client_with_ca(ca_pem)
}

/// Ensure a process-level rustls `CryptoProvider` is installed before we build
/// any `rustls::ClientConfig`.
///
/// With BOTH the `ring` and `aws-lc-rs` rustls features compiled in (reqwest
/// 0.12 enables the first, instant-acme and the AWS SDK the second), rustls
/// cannot auto-pick a process-level provider, and `ClientConfig::builder()`
/// panics with "Could not automatically determine the process-level
/// CryptoProvider". The server binary already installs one at startup
/// (`temps-cli`), so this only bites in standalone test/library contexts.
///
/// The provider is the workspace's (`temps_core::tls_provider`, ADR-129), and
/// installing it is idempotent, mirroring the lazy install in
/// `temps-providers-postgres` and `temps-cli`.
fn ensure_crypto_provider_installed() {
    temps_core::tls_provider::install_default();
}

fn build_http_client_with_ca(ca_pem: &[u8]) -> Result<Box<dyn HttpClient>, ProviderError> {
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::{client::legacy::Client as HyperClient, rt::TokioExecutor};
    use rustls::RootCertStore;

    let mut roots = RootCertStore::empty();

    // Load system roots first so the client can still reach other HTTPS endpoints.
    // `load_native_certs` returns a `CertificateResult` (not `Result`): best-effort
    // — but surface any load/add errors so an environment with no/partial system
    // trust store (minimal containers) is diagnosable instead of silently leaving
    // only the custom CA trusted. (Security review LOW.)
    let native = rustls_native_certs::load_native_certs();
    if !native.errors.is_empty() {
        tracing::warn!(
            error_count = native.errors.len(),
            "loading system root certificates reported errors; ACME client will trust \
             only the certs that loaded plus the supplied custom CA"
        );
    }
    for cert in native.certs {
        if let Err(e) = roots.add(cert) {
            tracing::warn!(error = %e, "failed to add a system root certificate to the ACME trust store");
        }
    }

    // Parse and add the caller-supplied CA PEM bundle.
    let mut cursor = std::io::Cursor::new(ca_pem);
    for cert in rustls_pemfile::certs(&mut cursor) {
        let cert = cert.map_err(|e| {
            ProviderError::Configuration(format!("Failed to parse custom CA PEM: {}", e))
        })?;
        roots.add(cert).map_err(|e| {
            ProviderError::Configuration(format!("Failed to add custom CA cert: {}", e))
        })?;
    }

    // Install the rustls crypto provider so `ClientConfig::builder()` does
    // not panic when both `ring` and `aws-lc-rs` are compiled in. See the
    // helper docs.
    ensure_crypto_provider_installed();

    let tls_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    // `https_only`: never silently fall back to plaintext, even if a
    // misconfigured `ACME_DIRECTORY_URL` uses `http://` — that would transmit
    // ACME account credentials/key material in cleartext. (Security review LOW.)
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls_config)
        .https_only()
        .enable_http1()
        .enable_http2()
        .build();

    // instant-acme 0.8.5 builds requests with a `BodyWrapper<Bytes>` body and
    // provides a blanket `impl HttpClient for HyperClient<C, BodyWrapper<Bytes>>`,
    // so the bare hyper client is directly usable as a `Box<dyn HttpClient>`.
    let client: HyperClient<_, instant_acme::BodyWrapper<bytes::Bytes>> =
        HyperClient::builder(TokioExecutor::new()).build(connector);

    Ok(Box::new(client))
}

/// A `rustls` server-certificate verifier that accepts ANY certificate without
/// performing chain, hostname, expiry, or signature validation.
///
/// ############################  DANGER  ############################
/// This DISABLES ALL TLS VERIFICATION. It exists SOLELY so the integration
/// test suite can talk to Pebble's self-signed `https://localhost:14000/dir`
/// ACME directory, which presents a cert no system trust store contains. It
/// MUST NEVER be reachable in production: the only thing that constructs it is
/// `build_insecure_http_client`, which is itself gated STRICTLY on the
/// `ACME_INSECURE=1` environment variable (a TEST-ONLY switch). Do not relax
/// that gate, do not call this from any non-test code path, and never set
/// `ACME_INSECURE` in a production deployment — doing so makes ACME traffic
/// trivially MITM-able.
/// ##################################################################
#[derive(Debug)]
struct NoCertVerifier {
    /// The signature schemes the underlying crypto provider can verify. We still
    /// have to advertise a non-empty, correct list here even though we accept
    /// every signature, otherwise rustls rejects the handshake.
    supported_schemes: Vec<rustls::SignatureScheme>,
}

impl rustls::client::danger::ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // DANGER: accept any certificate unconditionally (TEST-ONLY).
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls_pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        // DANGER: accept any signature unconditionally (TEST-ONLY).
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls_pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        // DANGER: accept any signature unconditionally (TEST-ONLY).
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported_schemes.clone()
    }
}

/// Build an `instant-acme`-compatible HTTP client that DISABLES TLS
/// verification entirely (accepts self-signed / invalid / expired certs).
///
/// ############################  DANGER  ############################
/// This client trusts every server certificate without validation. It is
/// TEST-ONLY and exists exclusively so the integration tests can reach
/// Pebble's self-signed ACME directory. The single caller
/// (`LetsEncryptProvider::acme_http_client`) invokes this ONLY when the
/// `ACME_INSECURE=1` environment variable is set. NEVER enable `ACME_INSECURE`
/// in production — it makes the ACME channel MITM-able and would let an
/// attacker issue/observe certificates for your domains.
/// ##################################################################
fn build_insecure_http_client() -> Result<Box<dyn HttpClient>, ProviderError> {
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::{client::legacy::Client as HyperClient, rt::TokioExecutor};

    // Pull the supported signature schemes from the workspace's crypto
    // provider so the no-verify verifier still advertises a correct scheme
    // list during the handshake.
    let supported_schemes = temps_core::tls_provider::crypto_provider()
        .signature_verification_algorithms
        .supported_schemes();

    let verifier = std::sync::Arc::new(NoCertVerifier { supported_schemes });

    // Install the rustls crypto provider so `ClientConfig::builder()` does
    // not panic when both `ring` and `aws-lc-rs` are compiled in. See the
    // helper docs.
    ensure_crypto_provider_installed();

    // DANGER: `.dangerous().with_custom_certificate_verifier(..)` installs the
    // no-verify verifier above, disabling all certificate validation.
    let tls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls_config)
        .https_only()
        .enable_http1()
        .enable_http2()
        .build();

    // instant-acme 0.8.5 builds requests with a `BodyWrapper<Bytes>` body and
    // provides a blanket `impl HttpClient for HyperClient<C, BodyWrapper<Bytes>>`,
    // so the bare hyper client is directly usable as a `Box<dyn HttpClient>`.
    // instant-acme injects its own User-Agent header (RFC 8555 §6.1) per request.
    let client: HyperClient<_, instant_acme::BodyWrapper<bytes::Bytes>> =
        HyperClient::builder(TokioExecutor::new()).build(connector);

    Ok(Box::new(client))
}

#[async_trait]
pub trait CertificateProvider: Send + Sync {
    async fn provision(
        &self,
        domain: &str,
        challenge: ChallengeType,
        email: &str,
    ) -> Result<ProvisioningResult, ProviderError>;

    /// [`Self::provision`], calling `order_going_out` right before the order
    /// is sent to the certificate authority: after every step that can fail
    /// without sending one (loading or creating the ACME account), so a
    /// caller charging orders against a cap charges only real ones. The
    /// default calls it first, for a provider with no such step.
    async fn provision_announcing_order(
        &self,
        domain: &str,
        challenge: ChallengeType,
        email: &str,
        order_going_out: &(dyn Fn() + Send + Sync),
    ) -> Result<ProvisioningResult, ProviderError> {
        order_going_out();
        self.provision(domain, challenge, email).await
    }

    async fn complete_challenge(
        &self,
        domain: &str,
        challenge_data: &ChallengeData,
        email: &str,
    ) -> Result<Certificate, ProviderError>;

    fn supported_challenges(&self) -> Vec<ChallengeType>;

    async fn validate_prerequisites(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<ValidationResult, ProviderError>;

    /// Cancel an existing ACME order for a domain
    /// This allows you to abandon a failed order and create a new one
    async fn cancel_order(&self, domain: &str) -> Result<(), ProviderError>;
}

/// ACME test-harness overrides, read once from the process environment when
/// a [`LetsEncryptProvider`] is built.
///
/// These are deliberately **not** settings. `ACME_DIRECTORY_URL` +
/// `ACME_INSECURE=1` are how the e2e workflows point a running `temps serve`
/// at a Pebble test CA (`.github/workflows/e2e-tests.yml`,
/// `apps-e2e-tests.yml`), and `ACME_CA_CERT_PEM` trusts a private ACME CA's
/// certificate instead of disabling verification. `ACME_INSECURE` disables
/// TLS verification of the ACME channel and must never be something an admin
/// can switch on from the console, so none of the three is stored in the
/// database. Embedders and tests use [`LetsEncryptProvider::with_directory_url`]
/// / [`LetsEncryptProvider::with_custom_ca_pem`] instead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AcmeHarnessOverrides {
    directory_url: Option<String>,
    ca_cert_pem_path: Option<String>,
    insecure_tls: bool,
}

impl AcmeHarnessOverrides {
    #[allow(
        clippy::disallowed_methods,
        reason = "test-harness overrides (Pebble in the e2e workflows) that must never be \
                  admin-editable settings; read once at provider construction"
    )]
    fn from_process_env() -> Self {
        Self::from_values(
            std::env::var("ACME_DIRECTORY_URL").ok().as_deref(),
            std::env::var("ACME_CA_CERT_PEM").ok().as_deref(),
            std::env::var("ACME_INSECURE").ok().as_deref(),
        )
    }

    /// Pure parsing, testable without process environment. `ACME_INSECURE`
    /// is honoured only for exactly `1`.
    fn from_values(
        directory_url: Option<&str>,
        ca_pem: Option<&str>,
        insecure: Option<&str>,
    ) -> Self {
        let non_empty = |value: Option<&str>| {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Self {
            directory_url: non_empty(directory_url),
            ca_cert_pem_path: non_empty(ca_pem),
            insecure_tls: insecure == Some("1"),
        }
    }
}

/// Where the Let's Encrypt environment (`production` / `staging`) comes from.
#[derive(Clone)]
enum AcmeEnvironmentSource {
    /// A fixed value: the `temps setup --letsencrypt-staging` flow, tests.
    Fixed(String),
    /// The `letsencrypt.environment` setting, read per operation from the
    /// settings cache so a change in Settings applies without a restart.
    Settings(Arc<temps_config::ConfigService>),
}

/// The default Let's Encrypt environment, and the only one whose
/// certificates browsers trust.
pub const LETSENCRYPT_PRODUCTION: &str = "production";

/// Deprecated environment variable replaced by `letsencrypt.environment`.
pub const LETSENCRYPT_MODE_ENV: &str = "LETSENCRYPT_MODE";
const LETSENCRYPT_ENVIRONMENT_SETTING: &str = "letsencrypt.environment";

/// One-release shim: read the deprecated `LETSENCRYPT_MODE` once at boot.
#[allow(
    clippy::disallowed_methods,
    reason = "one-release deprecation shim: read once at boot and persisted into \
              letsencrypt.environment; never read again at runtime"
)]
fn letsencrypt_mode_env_value() -> Option<String> {
    std::env::var(LETSENCRYPT_MODE_ENV).ok()
}

/// What `LETSENCRYPT_MODE` means for the stored `letsencrypt.environment`.
/// Any value other than `production` selected staging before this setting
/// was honoured, so it is normalised to `staging` to keep that behaviour.
pub fn plan_letsencrypt_mode_env_migration(
    env_value: Option<&str>,
    stored: &temps_config::LetsEncryptSettings,
) -> temps_config::EnvSettingMigration<String> {
    temps_config::decide_env_setting_migration(
        env_value,
        &stored.environment,
        &LETSENCRYPT_PRODUCTION.to_string(),
        |raw| {
            Ok(if raw == LETSENCRYPT_PRODUCTION {
                LETSENCRYPT_PRODUCTION.to_string()
            } else {
                "staging".to_string()
            })
        },
    )
}

/// Persist a deprecated `LETSENCRYPT_MODE` into `letsencrypt.environment`
/// once (when the setting is still `production`, its default), or warn that
/// it is ignored. Called by the domains plugin at startup. Failures are
/// logged and never block startup.
pub async fn migrate_letsencrypt_mode_env(
    config_service: &temps_config::ConfigService,
    audit: &dyn temps_core::AuditLogger,
) {
    migrate_letsencrypt_mode(letsencrypt_mode_env_value(), config_service, audit).await
}

/// [`migrate_letsencrypt_mode_env`] with the variable's value passed in, so
/// tests can run it boot after boot without touching process environment.
pub(crate) async fn migrate_letsencrypt_mode(
    env_value: Option<String>,
    config_service: &temps_config::ConfigService,
    audit: &dyn temps_core::AuditLogger,
) {
    let stored = match config_service.get_settings().await {
        Ok(settings) => settings.letsencrypt,
        Err(e) => {
            error!(
                "Failed to read letsencrypt settings; {} migration skipped this boot: {}",
                LETSENCRYPT_MODE_ENV, e
            );
            return;
        }
    };
    if env_value.is_none() && stored.environment != LETSENCRYPT_PRODUCTION {
        // Before this release the stored value was not used for issuance;
        // say so loudly now that it is.
        tracing::warn!(
            setting = LETSENCRYPT_ENVIRONMENT_SETTING,
            environment = %stored.environment,
            "letsencrypt.environment is '{}': new and renewed certificates are issued by the \
             Let's Encrypt staging CA and are NOT browser-trusted. Set it to 'production' in \
             Settings > Certificates if that is not intended",
            stored.environment
        );
    }
    let ledger = config_service.env_migration_ledger_or_empty().await;
    let plan = plan_letsencrypt_mode_env_migration(env_value.as_deref(), &stored)
        .unless_handled(&ledger, LETSENCRYPT_MODE_ENV);
    plan.log(LETSENCRYPT_MODE_ENV, LETSENCRYPT_ENVIRONMENT_SETTING);
    if plan.is_settled_without_write() {
        config_service
            .mark_env_migrations_handled(&[LETSENCRYPT_MODE_ENV])
            .await;
    }
    let Some(environment) = plan.into_persist() else {
        return;
    };
    match config_service
        .update_letsencrypt_settings(move |letsencrypt| letsencrypt.environment = environment)
        .await
    {
        Ok(_) => {
            config_service
                .mark_env_migrations_handled(&[LETSENCRYPT_MODE_ENV])
                .await;
            temps_config::record_env_setting_persisted(
                Some(audit),
                LETSENCRYPT_MODE_ENV,
                LETSENCRYPT_ENVIRONMENT_SETTING,
            )
            .await
        }
        Err(e) => error!(
            "Failed to persist {} into {}; the stored value applies: {}",
            LETSENCRYPT_MODE_ENV, LETSENCRYPT_ENVIRONMENT_SETTING, e
        ),
    }
}

pub struct LetsEncryptProvider {
    repository: Arc<dyn CertificateRepository>,
    environment: AcmeEnvironmentSource,
    /// Key of the certificates this provider orders, unless it follows the
    /// settings ([`Self::with_settings`]).
    key_algorithm: CertificateKeyAlgorithm,
    /// Optional PEM-encoded CA bundle to trust when connecting to the ACME
    /// directory. When `None` the default `hyper-rustls` client (native roots)
    /// is used. When `Some`, a custom hyper+hyper-rustls client is built with
    /// this CA added to the trust store — see `build_http_client_with_ca`.
    ///
    /// Use this for Pebble (test ACME CA) or internal corporate ACME servers
    /// whose CA is not in the system trust store. Set via `with_custom_ca_pem`
    /// or the `ACME_CA_CERT_PEM` env var (path to a PEM file). Do NOT use this
    /// to disable TLS verification — the custom-CA path still performs full
    /// chain validation against the explicitly-supplied CA.
    custom_ca_pem: Option<Vec<u8>>,
    /// ACME directory override (Pebble). `None` uses Let's Encrypt.
    directory_url: Option<String>,
    /// TEST-ONLY: disable TLS verification of the ACME channel. Only ever set
    /// from `ACME_INSECURE=1` — see [`AcmeHarnessOverrides`].
    insecure_tls: bool,
}

impl LetsEncryptProvider {
    /// A provider for the Let's Encrypt `production` environment. Call
    /// [`Self::with_settings`] to follow `letsencrypt.environment` instead, or
    /// [`Self::with_environment`] to fix it.
    pub fn new(repository: Arc<dyn CertificateRepository>) -> Self {
        let overrides = AcmeHarnessOverrides::from_process_env();
        // A configured but unreadable CA path is reported, not silently
        // dropped: without it the Pebble directory fails with a TLS error.
        let custom_ca_pem =
            overrides
                .ca_cert_pem_path
                .as_deref()
                .and_then(|path| match std::fs::read(path) {
                    Ok(pem) => Some(pem),
                    Err(e) => {
                        error!(
                            "ACME_CA_CERT_PEM points at '{}', which could not be read: {}",
                            path, e
                        );
                        None
                    }
                });

        Self {
            repository,
            environment: AcmeEnvironmentSource::Fixed(LETSENCRYPT_PRODUCTION.to_string()),
            key_algorithm: CertificateKeyAlgorithm::default(),
            custom_ca_pem,
            directory_url: overrides.directory_url,
            insecure_tls: overrides.insecure_tls,
        }
    }

    /// Follow the `letsencrypt.environment` and `letsencrypt.key_algorithm`
    /// settings.
    pub fn with_settings(mut self, config_service: Arc<temps_config::ConfigService>) -> Self {
        self.environment = AcmeEnvironmentSource::Settings(config_service);
        self
    }

    /// Use a fixed Let's Encrypt environment (`production` or `staging`).
    pub fn with_environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = AcmeEnvironmentSource::Fixed(environment.into());
        self
    }

    /// Order certificates with this key instead of the default one. Has no
    /// effect on a provider that follows the settings.
    pub fn with_key_algorithm(mut self, key_algorithm: CertificateKeyAlgorithm) -> Self {
        self.key_algorithm = key_algorithm;
        self
    }

    /// Use a custom ACME directory (e.g. a Pebble test CA) instead of Let's
    /// Encrypt. It must be `https://` whenever a custom CA is configured.
    pub fn with_directory_url(mut self, directory_url: impl Into<String>) -> Self {
        self.directory_url = Some(directory_url.into());
        self
    }

    /// Inject a custom CA PEM bundle into this provider. The provider will
    /// build a hyper+hyper-rustls client that trusts this CA in addition to
    /// the system roots. Intended for Pebble and corporate internal CAs.
    pub fn with_custom_ca_pem(mut self, ca_pem: Vec<u8>) -> Self {
        self.custom_ca_pem = Some(ca_pem);
        self
    }

    /// The Let's Encrypt environment for the operation about to run. A
    /// settings read failure falls back to `production`, whose certificates
    /// are browser-trusted, rather than failing the operation.
    async fn environment(&self) -> String {
        match &self.environment {
            AcmeEnvironmentSource::Fixed(environment) => environment.clone(),
            AcmeEnvironmentSource::Settings(config_service) => {
                match config_service.get_settings().await {
                    Ok(settings) => settings.letsencrypt.environment,
                    Err(e) => {
                        error!(
                            "Failed to read letsencrypt.environment; using {}: {}",
                            LETSENCRYPT_PRODUCTION, e
                        );
                        LETSENCRYPT_PRODUCTION.to_string()
                    }
                }
            }
        }
    }

    /// The key for the certificate about to be ordered. A settings read
    /// failure is an error: the certificate could not be stored either, and
    /// another key than the chosen one would go unnoticed until the next
    /// renewal. Read it before the ACME server is told anything, so that the
    /// same order can be tried again.
    pub async fn key_algorithm(&self) -> Result<CertificateKeyAlgorithm, ProviderError> {
        match &self.environment {
            AcmeEnvironmentSource::Fixed(_) => Ok(self.key_algorithm),
            AcmeEnvironmentSource::Settings(config_service) => config_service
                .get_settings()
                .await
                .map(|settings| settings.letsencrypt.key_algorithm)
                .map_err(|e| {
                    ProviderError::Configuration(format!(
                        "could not read letsencrypt.key_algorithm, so no certificate was \
                         requested: {e}"
                    ))
                }),
        }
    }

    fn get_acme_url(&self, environment: &str) -> String {
        // Custom ACME directory URL for testing (e.g., Pebble)
        if let Some(custom_url) = &self.directory_url {
            return custom_url.clone();
        }

        if environment == LETSENCRYPT_PRODUCTION {
            instant_acme::LetsEncrypt::Production.url().to_string()
        } else {
            instant_acme::LetsEncrypt::Staging.url().to_string()
        }
    }

    /// Decide which HTTP client `instant-acme` should use for this provider.
    ///
    /// Returns `Ok(None)` for the DEFAULT path (no custom client) so that
    /// `Account::create` / `Account::from_credentials` use `instant-acme`'s
    /// built-in client unchanged. Returns `Ok(Some(client))` only when a custom
    /// client is required:
    ///
    /// 1. `ACME_INSECURE=1` (TEST-ONLY) — builds a client that DISABLES TLS
    ///    verification so the integration tests can reach Pebble's self-signed
    ///    ACME directory. See the DANGER notice on `build_insecure_http_client`.
    ///    This takes precedence over the custom-CA path. It MUST NEVER be set in
    ///    production: it makes the ACME channel MITM-able.
    /// 2. A `custom_ca_pem` is configured (e.g. Pebble's CA, or a corporate
    ///    internal ACME CA) — builds a client that trusts that CA in addition
    ///    to the system roots while still performing FULL chain validation.
    ///
    /// When neither applies, behaviour is byte-for-byte identical to before
    /// (default `instant-acme` client, full system-root TLS validation).
    fn acme_http_client(
        &self,
        environment: &str,
    ) -> Result<Option<Box<dyn HttpClient>>, ProviderError> {
        // Whenever we build a custom client, the directory URL must be https://.
        // The custom connectors are https_only, but fail loudly here rather than
        // let a misconfigured http:// URL produce a confusing connect error.
        // (Security review LOW.)
        let needs_custom_client = self.insecure_tls || self.custom_ca_pem.is_some();
        if needs_custom_client {
            let url = self.get_acme_url(environment);
            if !url.starts_with("https://") {
                return Err(ProviderError::Configuration(format!(
                    "ACME directory URL must use https:// when a custom CA / insecure \
                     client is configured, got: {url}"
                )));
            }
        }

        // TEST-ONLY insecure path, set STRICTLY from ACME_INSECURE being exactly "1".
        // SECURITY: this disables TLS verification — never enable in production.
        if self.insecure_tls {
            tracing::warn!(
                "ACME_INSECURE=1 is set: TLS verification for the ACME directory is DISABLED. \
                 This is TEST-ONLY (Pebble) and MUST NEVER be used in production."
            );
            return Ok(Some(build_insecure_http_client()?));
        }

        if let Some(ca_pem) = &self.custom_ca_pem {
            return Ok(Some(build_http_client_with_ca(ca_pem)?));
        }

        Ok(None)
    }

    async fn get_or_create_acme_account(
        &self,
        email: &str,
    ) -> Result<(Account, AccountCredentials), ProviderError> {
        let environment = self.environment().await;
        info!(
            "Getting or creating ACME account for email: {} environment: {}",
            email, environment
        );

        if let Some(account) = self
            .repository
            .find_acme_account(email, &environment)
            .await?
        {
            let account_creds: AccountCredentials = serde_json::from_str(&account.credentials)
                .map_err(|e| {
                    ProviderError::Configuration(format!("Failed to deserialize account: {}", e))
                })?;

            let account_creds_clone = serde_json::from_str(&account.credentials).map_err(|e| {
                ProviderError::Configuration(format!("Failed to deserialize account: {}", e))
            })?;

            // 0.8.5 uses a builder: a custom HTTP client (Pebble CA / insecure)
            // selects `builder_with_http`; otherwise the default client builder.
            let builder = match self.acme_http_client(&environment)? {
                Some(http) => Account::builder_with_http(http),
                None => Account::builder().map_err(|e| {
                    ProviderError::Acme(format!("Failed to build ACME account client: {}", e))
                })?,
            };
            let acme_account = builder
                .from_credentials(account_creds)
                .await
                .map_err(|e| ProviderError::Acme(format!("Failed to load account: {}", e)))?;

            Ok((acme_account, account_creds_clone))
        } else {
            let acme_url = self.get_acme_url(&environment);
            let contact = format!("mailto:{}", email);
            let new_account = NewAccount {
                contact: &[contact.as_str()],
                terms_of_service_agreed: true,
                only_return_existing: false,
            };
            // 0.8.5 uses a builder + owned directory URL; `external_account` is None.
            let builder = match self.acme_http_client(&environment)? {
                Some(http) => Account::builder_with_http(http),
                None => Account::builder().map_err(|e| {
                    ProviderError::Acme(format!("Failed to build ACME account client: {}", e))
                })?,
            };
            let (acme_account, credentials) = builder.create(&new_account, acme_url, None).await?;

            let account_creds_str = serde_json::to_string(&credentials).map_err(|e| {
                ProviderError::Configuration(format!("Failed to serialize account: {}", e))
            })?;

            let acme_account_data = AcmeAccount {
                email: email.to_string(),
                environment,
                credentials: account_creds_str,
                created_at: Utc::now(),
            };

            self.repository.save_acme_account(acme_account_data).await?;

            Ok((acme_account, credentials))
        }
    }

    /// Finalize the ACME order, generate the CSR, and return the certificate.
    ///
    /// `challenge_type` is the actual challenge method that validated this
    /// order (`http-01` or `dns-01`). It is recorded as `verification_method`
    /// on the returned `Certificate` so `save_certificate` — and the renewal
    /// scheduler — see the real value instead of the former placeholder `"acme"`
    /// (ADR-041 §7a step b).
    async fn generate_certificate_from_order(
        &self,
        domain: &str,
        order: &mut Order,
        challenge_type: &str,
        key_algorithm: CertificateKeyAlgorithm,
    ) -> Result<Certificate, ProviderError> {
        let (private_key, csr) = certificate_request(domain, key_algorithm)?;

        // Finalize order. In instant-acme 0.8.5 the CSR-based finalize is
        // `finalize_csr` (`finalize` is the rcgen-convenience variant that
        // generates its own key+CSR — we build our own above, so use `finalize_csr`).
        order.finalize_csr(csr.der()).await?;

        // Wait for certificate
        let cert_chain_pem = loop {
            match order.certificate().await? {
                Some(cert) => break cert,
                None => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
            }
        };

        // Extract expiration time
        let expiration_time = self.extract_expiration_time(&cert_chain_pem)?;

        Ok(Certificate {
            id: 1,
            domain: domain.to_string(),
            certificate_pem: cert_chain_pem,
            private_key_pem: private_key.serialize_pem(),
            expiration_time,
            last_renewed: Some(Utc::now()),
            is_wildcard: domain.starts_with("*."),
            // ADR-041 §7a step (b): record the real challenge type, not "acme".
            // The renewal scheduler dispatches on this value; "acme" was silently
            // never renewed because it matched no arm.
            verification_method: challenge_type.to_string(),
            status: CertificateStatus::Active,
        })
    }

    fn extract_expiration_time(&self, cert_pem: &str) -> Result<UtcDateTime, ProviderError> {
        let (_, pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes()).map_err(|e| {
            ProviderError::CertificateGeneration(format!("Failed to parse PEM: {}", e))
        })?;

        let x509 = pem.parse_x509().map_err(|e| {
            ProviderError::CertificateGeneration(format!("Failed to parse X509: {}", e))
        })?;

        let not_after = x509.validity().not_after;

        let expiration_time = chrono::Utc
            .timestamp_opt(not_after.timestamp(), 0)
            .single()
            .ok_or_else(|| {
                ProviderError::CertificateGeneration("Invalid expiration timestamp".to_string())
            })?;

        Ok(expiration_time)
    }

    async fn handle_http_challenge(
        &self,
        domain: &str,
        order: &mut Order,
    ) -> Result<ChallengeData, ProviderError> {
        // Capture the order URL before borrowing `order` mutably for the
        // authorization stream (0.8.5: `authorizations()` takes `&mut self`).
        let order_url = order.url().to_string();

        // 0.8.5: drive the `Authorizations` stream. HTTP-01 single-domain orders
        // have exactly one authorization; take the first one.
        let mut authzs = order.authorizations();
        let mut handle = authzs
            .next()
            .await
            .ok_or_else(|| ProviderError::ValidationFailed("No authorizations found".to_string()))?
            .map_err(|e| ProviderError::Acme(format!("Failed to fetch authorization: {}", e)))?;

        // Check authorization status (read via Deref to AuthorizationState).
        match handle.status {
            AuthorizationStatus::Valid => {
                // This shouldn't happen since we check all_valid before calling this,
                // but handle it gracefully.
                return Err(ProviderError::ValidationFailed(
                    "Authorization is already valid, no challenge needed".to_string(),
                ));
            }
            AuthorizationStatus::Pending => {
                // Need to complete challenge.
            }
            other => {
                return Err(ProviderError::ValidationFailed(format!(
                    "Authorization has unexpected status: {:?}",
                    other
                )));
            }
        }

        let challenge = handle.challenge(AcmeChallengeType::Http01).ok_or_else(|| {
            ProviderError::UnsupportedChallenge("No HTTP-01 challenge found".to_string())
        })?;

        let key_auth = challenge.key_authorization();

        Ok(ChallengeData {
            challenge_type: ChallengeType::Http01,
            domain: domain.to_string(),
            token: challenge.token.clone(),
            key_authorization: key_auth.as_str().to_string(),
            validation_url: Some(challenge.url.clone()),
            dns_txt_records: vec![], // No DNS records for HTTP-01
            order_url: Some(order_url),
        })
    }

    async fn handle_dns_challenge(
        &self,
        domain: &str,
        order: &mut Order,
    ) -> Result<ChallengeData, ProviderError> {
        // Capture the order URL before the mutable authorization-stream borrow.
        let order_url = order.url().to_string();

        // Extract base domain for DNS record name
        let dns_record_domain = domain.strip_prefix("*.").unwrap_or(domain);

        // For wildcard domains with base domain, we'll have multiple authorizations.
        // Collect ALL DNS TXT records that need to be added.
        let mut dns_txt_records = Vec::new();
        let mut first_challenge_url: Option<String> = None;
        let mut first_token = String::new();
        let mut first_key_auth = String::new();
        let mut saw_any = false;

        // 0.8.5: drive the `Authorizations` stream off `&mut order`.
        let mut authzs = order.authorizations();
        while let Some(result) = authzs.next().await {
            let mut handle = result.map_err(|e| {
                ProviderError::Acme(format!("Failed to fetch authorization: {}", e))
            })?;
            saw_any = true;

            // The identifier is borrowed from the handle; format it to an owned
            // string for diagnostics so it does not outlive the handle reborrow.
            let identifier = handle.identifier().to_string();

            // Skip authorizations that are already valid (cached from previous validation).
            // ACME servers cache successful validations for ~30 days, so we may encounter
            // authorizations that don't need new challenges.
            match handle.status {
                AuthorizationStatus::Valid => {
                    debug!(
                        "Authorization for {} is already valid, skipping challenge",
                        identifier
                    );
                    continue;
                }
                AuthorizationStatus::Pending => {
                    // Need to complete challenge.
                }
                other => {
                    return Err(ProviderError::ValidationFailed(format!(
                        "Authorization for {} has unexpected status: {:?}",
                        identifier, other
                    )));
                }
            }

            let challenge = handle.challenge(AcmeChallengeType::Dns01).ok_or_else(|| {
                ProviderError::UnsupportedChallenge(format!(
                    "No DNS-01 challenge found for {}",
                    identifier
                ))
            })?;

            let key_auth = challenge.key_authorization();
            // 0.8.5: `KeyAuthorization::dns_value()` computes base64url(SHA256(..))
            // for us, replacing the previous manual Sha256 + URL_SAFE_NO_PAD block.
            let txt_value = key_auth.dns_value();
            let challenge_url = challenge.url.clone();
            let token = challenge.token.clone();
            let key_auth_str = key_auth.as_str().to_string();

            // Add DNS TXT record with its validation URL.
            dns_txt_records.push(DnsTxtRecord {
                name: format!("_acme-challenge.{}", dns_record_domain),
                value: txt_value,
                validation_url: challenge_url.clone(),
            });

            // Store first challenge details for backward compatibility.
            if first_challenge_url.is_none() {
                first_challenge_url = Some(challenge_url);
                first_token = token;
                first_key_auth = key_auth_str;
            }
        }

        if !saw_any {
            return Err(ProviderError::ValidationFailed(
                "No authorizations found".to_string(),
            ));
        }

        info!(
            "DNS-01 challenge for {}: {} TXT record(s) to add to _acme-challenge.{}",
            domain,
            dns_txt_records.len(),
            dns_record_domain
        );

        Ok(ChallengeData {
            challenge_type: ChallengeType::Dns01,
            domain: domain.to_string(),
            token: first_token,
            key_authorization: first_key_auth,
            validation_url: first_challenge_url,
            dns_txt_records,
            order_url: Some(order_url),
        })
    }

    async fn wait_for_order_ready(
        &self,
        order: &mut Order,
        domain: &str,
    ) -> Result<(), ProviderError> {
        const MAX_ATTEMPTS: u8 = 6;
        const BASE_DELAY_SECS: u64 = 1;
        const MAX_DELAY_SECS: u64 = 30;

        for attempt in 1..=MAX_ATTEMPTS {
            // Exponential backoff: 1s, 2s, 4s, 8s, 16s, 30s (capped)
            let delay_secs = std::cmp::min(
                BASE_DELAY_SECS * 2u64.pow((attempt - 1) as u32),
                MAX_DELAY_SECS,
            );
            tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
            let state = order.refresh().await?;

            match state.status {
                OrderStatus::Ready => {
                    info!("Order is ready after {} attempt(s)", attempt);
                    return Ok(());
                }
                OrderStatus::Invalid => {
                    // Pull the per-challenge error detail off the order's
                    // authorizations so the failure is actionable (e.g. the ACME
                    // server's "Connection refused" / "incorrect key
                    // authorization" message) instead of a bare "validation
                    // failed". Best-effort: if we cannot fetch the detail we
                    // still return a typed error.
                    let detail = self.collect_authorization_errors(order).await;
                    let error_msg = if detail.is_empty() {
                        format!("Order validation failed after {} attempt(s)", attempt)
                    } else {
                        format!(
                            "Order validation failed after {} attempt(s): {}",
                            attempt, detail
                        )
                    };
                    error!("{}", error_msg);
                    return Err(ProviderError::ChallengeInvalidated {
                        domain: domain.to_string(),
                        order_url: order.url().to_string(),
                        detail: error_msg,
                    });
                }
                _ => {
                    if attempt < MAX_ATTEMPTS {
                        let next_delay = std::cmp::min(
                            BASE_DELAY_SECS * 2u64.pow(attempt as u32),
                            MAX_DELAY_SECS,
                        );
                        info!(
                            "Order not ready yet (attempt {}/{}), retrying in {}s",
                            attempt, MAX_ATTEMPTS, next_delay
                        );
                    } else {
                        let error_msg =
                            format!("Order validation timed out after {} attempts", MAX_ATTEMPTS);
                        error!("{}", error_msg);
                        return Err(ProviderError::ChallengeFailed(error_msg));
                    }
                }
            }
        }

        // This should never be reached due to the loop logic, but added for completeness
        Err(ProviderError::ChallengeFailed(format!(
            "Order validation timed out after {} attempts",
            MAX_ATTEMPTS
        )))
    }

    /// Render the per-challenge ACME errors (type + detail) recorded on one
    /// authorization as a single string; empty when none carries an error.
    fn challenge_error_summary(identifier: &str, authorization: &AuthorizationState) -> String {
        authorization
            .challenges
            .iter()
            .filter_map(|challenge| {
                challenge.error.as_ref().map(|err| {
                    format!(
                        "[{} {:?}] {}: {}",
                        identifier,
                        challenge.r#type,
                        err.r#type.as_deref().unwrap_or("(no type)"),
                        err.detail.as_deref().unwrap_or("(no detail)")
                    )
                })
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Walk the order's authorizations and collect any per-challenge ACME error
    /// details (type + detail) into a single human-readable string. Used to turn
    /// a bare `OrderStatus::Invalid` into an actionable message. Best-effort: a
    /// fetch failure simply contributes its own message rather than aborting.
    async fn collect_authorization_errors(&self, order: &mut Order) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut authzs = order.authorizations();
        while let Some(result) = authzs.next().await {
            match result {
                Ok(handle) => {
                    let identifier = handle.identifier().to_string();
                    let summary = Self::challenge_error_summary(&identifier, &handle);
                    if !summary.is_empty() {
                        parts.push(summary);
                    }
                }
                Err(e) => parts.push(format!("failed to fetch authorization: {}", e)),
            }
        }
        parts.join("; ")
    }
}

#[async_trait]
impl CertificateProvider for LetsEncryptProvider {
    async fn provision(
        &self,
        domain: &str,
        challenge: ChallengeType,
        email: &str,
    ) -> Result<ProvisioningResult, ProviderError> {
        self.provision_announcing_order(domain, challenge, email, &|| {})
            .await
    }

    async fn provision_announcing_order(
        &self,
        domain: &str,
        challenge: ChallengeType,
        email: &str,
        order_going_out: &(dyn Fn() + Send + Sync),
    ) -> Result<ProvisioningResult, ProviderError> {
        info!(
            "Provisioning certificate for domain: {} using {:?} with email: {}",
            domain, challenge, email
        );

        // Wildcard domains MUST use DNS-01 challenge
        if domain.starts_with("*.") && challenge != ChallengeType::Dns01 {
            return Err(ProviderError::UnsupportedChallenge(
                format!("Wildcard domain '{}' requires DNS-01 challenge. HTTP-01 is not supported for wildcards.", domain)
            ));
        }

        // For wildcard domains, also request the base domain in the same certificate
        // e.g., if domain is "*.example.com", request both "*.example.com" and "example.com"
        let identifiers = if let Some(base_domain) = domain.strip_prefix("*.") {
            // Remove "*." prefix
            info!(
                "Requesting wildcard certificate for {} - including base domain {}",
                domain, base_domain
            );
            vec![
                Identifier::Dns(domain.to_string()),
                Identifier::Dns(base_domain.to_string()),
            ]
        } else {
            vec![Identifier::Dns(domain.to_string())]
        };

        let key_algorithm = self.key_algorithm().await?;
        let (acme_account, _) = self.get_or_create_acme_account(email).await?;

        // Every step that could fail without an order is done: from here the
        // order is sent, and counts as sent even if it then fails.
        order_going_out();
        // 0.8.5: `NewOrder` fields are private — use the constructor.
        let mut order = acme_account.new_order(&NewOrder::new(&identifiers)).await?;

        // Canonical challenge-type string for stamping on the certificate (ADR-041 §7a b).
        let challenge_type_str = match challenge {
            ChallengeType::Http01 => "http-01",
            ChallengeType::Dns01 => "dns-01",
        };

        // Check if order is already ready (renewal case)
        if order.state().status == OrderStatus::Ready {
            info!("Order is already ready, generating certificate");
            let cert = self
                .generate_certificate_from_order(
                    domain,
                    &mut order,
                    challenge_type_str,
                    key_algorithm,
                )
                .await?;
            return Ok(ProvisioningResult::Certificate(cert));
        }

        // Check if all authorizations are already valid (cached from previous validation).
        // This can happen when Let's Encrypt has cached the authorization (~30 days).
        // 0.8.5: drive the `Authorizations` stream to inspect each status. Fetched
        // state is cached on the order, so the handlers below re-iterate without
        // additional network round-trips.
        let mut authz_count: usize = 0;
        let mut all_valid = true;
        {
            let mut authzs = order.authorizations();
            while let Some(result) = authzs.next().await {
                let handle = result.map_err(|e| {
                    ProviderError::Acme(format!("Failed to fetch authorization: {}", e))
                })?;
                authz_count += 1;
                if handle.status != AuthorizationStatus::Valid {
                    all_valid = false;
                }
            }
        }

        if all_valid && authz_count > 0 {
            info!(
                "All {} authorizations are already valid (cached), generating certificate directly",
                authz_count
            );
            let cert = self
                .generate_certificate_from_order(
                    domain,
                    &mut order,
                    challenge_type_str,
                    key_algorithm,
                )
                .await?;
            return Ok(ProvisioningResult::Certificate(cert));
        }

        match challenge {
            ChallengeType::Http01 => {
                let challenge_data = self.handle_http_challenge(domain, &mut order).await?;
                Ok(ProvisioningResult::Challenge(challenge_data))
            }
            ChallengeType::Dns01 => {
                let challenge_data = self.handle_dns_challenge(domain, &mut order).await?;
                Ok(ProvisioningResult::Challenge(challenge_data))
            }
        }
    }

    async fn complete_challenge(
        &self,
        domain: &str,
        challenge_data: &ChallengeData,
        email: &str,
    ) -> Result<Certificate, ProviderError> {
        debug!(
            "Completing {:?} challenge for domain: {} with email: {}",
            challenge_data.challenge_type, domain, email
        );

        let key_algorithm = self.key_algorithm().await?;
        let (acme_account, _) = self.get_or_create_acme_account(email).await?;

        // Load the existing order using the stored order URL
        let order_url = challenge_data.order_url.as_ref().ok_or_else(|| {
            ProviderError::Configuration("Order URL not found in challenge data".to_string())
        })?;

        debug!("Loading existing ACME order from URL: {}", order_url);
        let mut order = acme_account.order(order_url.clone()).await?;

        // An order the ACME server already marked invalid can never be
        // finalized, and its challenges can no longer be set ready. Fail with
        // a typed error up front instead of letting the server reject the
        // challenge update with an opaque "cannot update challenge" message.
        if order.state().status == OrderStatus::Invalid {
            let detail = self.collect_authorization_errors(&mut order).await;
            return Err(ProviderError::ChallengeInvalidated {
                domain: domain.to_string(),
                order_url: order_url.clone(),
                detail: if detail.is_empty() {
                    "the ACME server reports the order as invalid".to_string()
                } else {
                    detail
                },
            });
        }

        // 0.8.5: `Order::set_challenge_ready(url)` was removed. Instead, drive the
        // `Authorizations` stream, obtain the `ChallengeHandle` for the requested
        // type on each (still-pending) authorization, and call `set_ready()` on it
        // (the handle carries its own challenge URL). This preserves the previous
        // behaviour: HTTP-01 marks the single challenge ready; DNS-01 marks every
        // authorization's challenge ready (important for wildcards with multiple
        // authorizations).
        let acme_challenge_type = match challenge_data.challenge_type {
            ChallengeType::Http01 => AcmeChallengeType::Http01,
            ChallengeType::Dns01 => {
                if challenge_data.dns_txt_records.is_empty() {
                    return Err(ProviderError::Configuration(
                        "No DNS TXT records found for DNS-01 challenge".to_string(),
                    ));
                }
                AcmeChallengeType::Dns01
            }
        };

        let mut marked_ready: usize = 0;
        {
            let mut authzs = order.authorizations();
            while let Some(result) = authzs.next().await {
                let mut handle = result.map_err(|e| {
                    ProviderError::Acme(format!("Failed to fetch authorization: {}", e))
                })?;

                // Skip authorizations that are already valid (cached validations).
                if handle.status == AuthorizationStatus::Valid {
                    continue;
                }

                // A non-pending authorization cannot be re-submitted. Invalid
                // (validation already failed), expired, revoked and
                // deactivated are all terminal on the ACME side.
                if handle.status != AuthorizationStatus::Pending {
                    let identifier = handle.identifier().to_string();
                    let status = handle.status;
                    let mut detail = Self::challenge_error_summary(&identifier, &handle);
                    if detail.is_empty() {
                        detail = format!(
                            "authorization for {} is {:?} on the ACME server",
                            identifier, status
                        );
                    }
                    return Err(ProviderError::ChallengeInvalidated {
                        domain: domain.to_string(),
                        order_url: order_url.clone(),
                        detail,
                    });
                }

                let mut challenge =
                    handle
                        .challenge(acme_challenge_type.clone())
                        .ok_or_else(|| {
                            ProviderError::UnsupportedChallenge(format!(
                            "No {:?} challenge found for authorization while completing challenge",
                            acme_challenge_type
                        ))
                        })?;

                debug!(
                    "Setting {:?} challenge ready for domain {} (URL: {})",
                    challenge_data.challenge_type, domain, challenge.url
                );
                challenge.set_ready().await?;
                marked_ready += 1;
            }
        }

        if marked_ready == 0 {
            return Err(ProviderError::Configuration(format!(
                "No pending {:?} challenge found for domain {} when completing challenge",
                challenge_data.challenge_type, domain
            )));
        }

        // Wait for validation
        self.wait_for_order_ready(&mut order, domain).await?;

        // Generate certificate, stamping the real challenge type (ADR-041 §7a b).
        let challenge_type_str = match challenge_data.challenge_type {
            ChallengeType::Http01 => "http-01",
            ChallengeType::Dns01 => "dns-01",
        };
        self.generate_certificate_from_order(domain, &mut order, challenge_type_str, key_algorithm)
            .await
    }

    fn supported_challenges(&self) -> Vec<ChallengeType> {
        vec![ChallengeType::Http01, ChallengeType::Dns01]
    }

    async fn validate_prerequisites(
        &self,
        domain: &str,
        email: &str,
    ) -> Result<ValidationResult, ProviderError> {
        let mut result = ValidationResult {
            is_valid: true,
            errors: Vec::new(),
            warnings: Vec::new(),
        };

        // Check if email is configured
        if email.is_empty() {
            result.is_valid = false;
            result.errors.push("ACME email not configured".to_string());
        }

        // Check domain format
        if domain.is_empty() {
            result.is_valid = false;
            result.errors.push("Domain cannot be empty".to_string());
        }

        // Warn about staging environment
        let environment = self.environment().await;
        if environment != LETSENCRYPT_PRODUCTION {
            result.warnings.push(format!(
                "Using {} environment - certificates will not be trusted",
                environment
            ));
        }

        Ok(result)
    }

    async fn cancel_order(&self, domain: &str) -> Result<(), ProviderError> {
        info!("Canceling ACME order for domain: {}", domain);

        // Note: We can't directly access the DB from the provider, so we'll just
        // return success. The actual cancellation happens when creating a new order.
        // ACME doesn't require explicit order cancellation - orders expire after some time.

        info!(
            "ACME order cancellation requested for domain: {}. New order can be created.",
            domain
        );
        Ok(())
    }
}

// Additional methods specific to LetsEncryptProvider
impl LetsEncryptProvider {
    /// Fetch live challenge validation status from Let's Encrypt
    /// This fetches the current state of the challenge directly from the ACME server
    pub async fn get_challenge_status(
        &self,
        order_url: &str,
        email: &str,
    ) -> Result<Option<serde_json::Value>, ProviderError> {
        debug!("Fetching live challenge status for order: {}", order_url);

        let (acme_account, _) = self.get_or_create_acme_account(email).await?;

        // Load the order from Let's Encrypt
        let mut order = acme_account.order(order_url.to_string()).await?;

        // 0.8.5: drive the `Authorizations` stream. We only inspect the first
        // authorization's challenges (typically one per single-domain order).
        let mut authzs = order.authorizations();
        let handle = match authzs.next().await {
            Some(result) => result.map_err(|e| {
                ProviderError::Acme(format!("Failed to fetch authorization: {}", e))
            })?,
            None => {
                debug!("No authorizations found for order");
                return Ok(None);
            }
        };

        // `challenges` is reachable on `AuthorizationState` via `Deref`.
        let challenge = handle.challenges.iter().find(|c| {
            matches!(
                c.r#type,
                AcmeChallengeType::Http01 | AcmeChallengeType::Dns01
            )
        });

        if let Some(challenge) = challenge {
            // Convert challenge to JSON format matching Let's Encrypt response
            let challenge_json = serde_json::json!({
                "type": match challenge.r#type {
                    AcmeChallengeType::Http01 => "http-01",
                    AcmeChallengeType::Dns01 => "dns-01",
                    _ => "unknown"
                },
                "url": challenge.url,
                "status": format!("{:?}", challenge.status).to_lowercase(),
                "error": challenge.error.as_ref().map(|e| serde_json::json!({
                    "type": e.r#type,
                    "detail": e.detail,
                    "status": e.status
                })),
                "token": challenge.token
            });

            Ok(Some(challenge_json))
        } else {
            debug!("No HTTP-01 or DNS-01 challenge found");
            Ok(None)
        }
    }
}

impl From<super::errors::RepositoryError> for ProviderError {
    fn from(err: super::errors::RepositoryError) -> Self {
        use super::errors::RepositoryError;
        match err {
            RepositoryError::NotFound(msg) => ProviderError::Internal(msg),
            RepositoryError::Database(msg) => ProviderError::Internal(msg),
            _ => ProviderError::Internal(err.to_string()),
        }
    }
}

/// A fresh `key_algorithm` private key for `domain` and the signing request
/// made with it. A wildcard's request also names its base domain.
fn certificate_request(
    domain: &str,
    key_algorithm: CertificateKeyAlgorithm,
) -> Result<(KeyPair, CertificateSigningRequest), ProviderError> {
    let names = if let Some(base_domain) = domain.strip_prefix("*.") {
        vec![domain.to_string(), base_domain.to_string()]
    } else {
        vec![domain.to_string()]
    };
    let mut params = CertificateParams::new(names)?;
    params.distinguished_name = DistinguishedName::new();

    // Named, not left to `rcgen`'s default, which changes between releases.
    let private_key = KeyPair::generate_for(match key_algorithm {
        CertificateKeyAlgorithm::EcdsaP384 => &PKCS_ECDSA_P384_SHA384,
        CertificateKeyAlgorithm::EcdsaP256 => &PKCS_ECDSA_P256_SHA256,
    })?;
    let csr = params.serialize_request(&private_key)?;
    Ok((private_key, csr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::repository::test_utils::MockCertificateRepository;

    /// The key a certificate is ordered with, and that the request is for it.
    #[test]
    fn a_public_certificate_is_requested_for_the_chosen_key() {
        use x509_parser::prelude::{FromDer, X509CertificationRequest};

        for (chosen, expected) in [
            (CertificateKeyAlgorithm::default(), &PKCS_ECDSA_P384_SHA384),
            (CertificateKeyAlgorithm::EcdsaP384, &PKCS_ECDSA_P384_SHA384),
            (CertificateKeyAlgorithm::EcdsaP256, &PKCS_ECDSA_P256_SHA256),
        ] {
            for domain in ["app.example.com", "*.example.com"] {
                let (key, csr) = certificate_request(domain, chosen).unwrap();
                let pem = key.serialize_pem();
                assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----"), "PKCS#8");
                assert_eq!(KeyPair::from_pem(&pem).unwrap().algorithm(), expected);

                let (_, request) = X509CertificationRequest::from_der(csr.der()).unwrap();
                let public_key = &request.certification_request_info.subject_pki;
                assert_eq!(
                    public_key.subject_public_key.data.as_ref(),
                    key.public_key_raw(),
                    "the request is for the key that is stored"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_provider_orders_p384_unless_told_otherwise() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = LetsEncryptProvider::new(repo.clone()).with_environment("staging");
        assert_eq!(
            provider.key_algorithm().await.unwrap(),
            CertificateKeyAlgorithm::EcdsaP384
        );
        let provider =
            LetsEncryptProvider::new(repo).with_key_algorithm(CertificateKeyAlgorithm::EcdsaP256);
        assert_eq!(
            provider.key_algorithm().await.unwrap(),
            CertificateKeyAlgorithm::EcdsaP256
        );
    }

    #[tokio::test]
    async fn a_provider_that_follows_the_settings_uses_the_stored_key() {
        use sea_orm::{DatabaseBackend, MockDatabase};
        let row = temps_entities::settings::Model {
            id: 1,
            data: serde_json::json!({ "letsencrypt": { "key_algorithm": "ecdsa-p256" } }),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[row]])
            .into_connection();
        let config_service = temps_config::ConfigService::new(
            Arc::new(shim_test_server_config(std::env::temp_dir())),
            Arc::new(db),
        );
        let provider = LetsEncryptProvider::new(Arc::new(MockCertificateRepository::new()))
            .with_settings(Arc::new(config_service));
        assert_eq!(
            provider.key_algorithm().await.unwrap(),
            CertificateKeyAlgorithm::EcdsaP256
        );
    }

    /// The default is not used in place of a choice nobody could read.
    #[tokio::test]
    async fn no_key_is_picked_when_the_settings_cannot_be_read() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection lost".to_string())])
            .into_connection();
        let config_service = temps_config::ConfigService::new(
            Arc::new(shim_test_server_config(std::env::temp_dir())),
            Arc::new(db),
        );
        let provider = LetsEncryptProvider::new(Arc::new(MockCertificateRepository::new()))
            .with_settings(Arc::new(config_service));
        let error = provider.key_algorithm().await.unwrap_err();
        assert!(matches!(error, ProviderError::Configuration(_)), "{error}");
        assert!(error.to_string().contains("connection lost"), "{error}");
    }

    /// A validated order that is then not finalized cannot be tried again, so
    /// the choice is read before an order is sent or its challenge submitted.
    #[tokio::test]
    async fn an_unreadable_key_choice_leaves_the_order_untouched() {
        use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
        use std::sync::atomic::{AtomicBool, Ordering};
        let lost = || DbErr::Custom("connection lost".to_string());
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([lost(), lost()])
            .into_connection();
        let config_service = temps_config::ConfigService::new(
            Arc::new(shim_test_server_config(std::env::temp_dir())),
            Arc::new(db),
        );
        // No answer is expected from this directory: nothing may ask it.
        let provider = LetsEncryptProvider::new(Arc::new(MockCertificateRepository::new()))
            .with_directory_url("https://127.0.0.1:1/directory")
            .with_settings(Arc::new(config_service));

        let sent = AtomicBool::new(false);
        let error = provider
            .provision_announcing_order(
                "app.example.com",
                ChallengeType::Http01,
                "ops@example.com",
                &|| sent.store(true, Ordering::SeqCst),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("key_algorithm"), "{error}");
        assert!(!sent.load(Ordering::SeqCst), "no order is sent");

        let challenge = ChallengeData {
            challenge_type: ChallengeType::Http01,
            domain: "app.example.com".to_string(),
            token: "token".to_string(),
            key_authorization: "authorization".to_string(),
            validation_url: None,
            dns_txt_records: vec![],
            order_url: Some("https://127.0.0.1:1/order/1".to_string()),
        };
        let error = provider
            .complete_challenge("app.example.com", &challenge, "ops@example.com")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("key_algorithm"), "{error}");
    }

    #[tokio::test]
    async fn test_letsencrypt_provider_validation() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = LetsEncryptProvider::new(repo).with_environment("staging");

        let result = provider
            .validate_prerequisites("example.com", "test@example.com")
            .await
            .unwrap();
        assert!(result.is_valid);
        assert_eq!(result.warnings.len(), 1); // Staging environment warning
    }

    #[tokio::test]
    async fn production_is_the_default_environment() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = LetsEncryptProvider::new(repo);
        let result = provider
            .validate_prerequisites("example.com", "test@example.com")
            .await
            .unwrap();
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn letsencrypt_mode_is_persisted_only_over_the_default() {
        use temps_config::EnvSettingMigration;
        let default = temps_config::LetsEncryptSettings::default();
        assert_eq!(
            plan_letsencrypt_mode_env_migration(Some("staging"), &default),
            EnvSettingMigration::Persist("staging".to_string())
        );
        // Any non-production value meant staging before; keep that.
        assert_eq!(
            plan_letsencrypt_mode_env_migration(Some("test"), &default),
            EnvSettingMigration::Persist("staging".to_string())
        );
        assert_eq!(
            plan_letsencrypt_mode_env_migration(Some("production"), &default),
            EnvSettingMigration::AlreadyPersisted
        );
        assert_eq!(
            plan_letsencrypt_mode_env_migration(None, &default),
            EnvSettingMigration::EnvUnset
        );

        let staging = temps_config::LetsEncryptSettings {
            environment: "staging".to_string(),
            ..Default::default()
        };
        assert_eq!(
            plan_letsencrypt_mode_env_migration(Some("production"), &staging),
            EnvSettingMigration::SettingAlreadySet
        );
    }

    #[test]
    fn acme_insecure_requires_exactly_one() {
        assert!(AcmeHarnessOverrides::from_values(None, None, Some("1")).insecure_tls);
        for value in [Some("true"), Some("yes"), Some(" 1"), Some("0"), None] {
            assert!(!AcmeHarnessOverrides::from_values(None, None, value).insecure_tls);
        }
    }

    #[test]
    fn acme_overrides_ignore_blank_values() {
        let overrides = AcmeHarnessOverrides::from_values(Some("  "), Some(""), None);
        assert_eq!(overrides, AcmeHarnessOverrides::default());
        let overrides =
            AcmeHarnessOverrides::from_values(Some("https://localhost:14000/dir"), None, None);
        assert_eq!(
            overrides.directory_url.as_deref(),
            Some("https://localhost:14000/dir")
        );
    }

    #[test]
    fn directory_override_wins_over_the_environment() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider =
            LetsEncryptProvider::new(repo).with_directory_url("https://pebble:14000/dir");
        assert_eq!(
            provider.get_acme_url("production"),
            "https://pebble:14000/dir"
        );
    }

    #[tokio::test]
    async fn test_supported_challenges() {
        let repo = Arc::new(MockCertificateRepository::new());
        let provider = LetsEncryptProvider::new(repo);

        let challenges = provider.supported_challenges();
        assert_eq!(challenges.len(), 2);
        assert!(challenges.contains(&ChallengeType::Http01));
    }

    fn shim_test_server_config(data_dir: std::path::PathBuf) -> temps_config::ServerConfig {
        temps_config::ServerConfig {
            address: "127.0.0.1:0".to_string(),
            database_url: "postgres://unused".to_string(),
            tls_address: None,
            console_address: "127.0.0.1:0".to_string(),
            console_admin_address: None,
            console_ingress_address: None,
            admin_allowed_ips: vec![],
            admin_allowed_hosts: vec![],
            admin_trust_forwarded_for: false,
            data_dir,
            auth_secret: "test-secret".to_string(),
            encryption_key: "test-key".to_string(),
            api_base_url: "/api".to_string(),
            postgres_max_connections: None,
            postgres_min_connections: None,
            postgres_connect_timeout_secs: None,
            postgres_acquire_timeout_secs: None,
            postgres_idle_timeout_secs: None,
            postgres_max_lifetime_secs: None,
            clickhouse_url: None,
            clickhouse_database: None,
            clickhouse_user: None,
            clickhouse_password: None,
            docker_extra_networks: vec![],
        }
    }

    /// The `LETSENCRYPT_MODE` shim end to end on a real database, with the
    /// real audit service: a boot with the variable set stores the setting
    /// in the settings row together with the ledger entry that keeps later
    /// boots from re-applying it, and writes one audit row naming the
    /// variable and the setting (never the value) with the server as the
    /// actor. A second boot with the variable still set changes neither.
    #[tokio::test]
    async fn letsencrypt_mode_shim_persists_the_setting_and_its_audit_row_together() {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::{audit_logs, settings};
        use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

        let test_db = match TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable; skipping LETSENCRYPT_MODE shim test: {error}");
                return;
            }
            Err(error) => panic!("failed to create test database: {error}"),
        };
        let db = test_db.connection_arc();
        let config_service = temps_config::ConfigService::new(
            Arc::new(shim_test_server_config(std::env::temp_dir().join(format!(
                "temps-letsencrypt-shim-{}",
                uuid::Uuid::new_v4()
            )))),
            db.clone(),
        );
        let geoip = Arc::new(temps_geo::GeoIpService::Mock(
            temps_geo::MockGeoIpService::new(),
        ));
        let audit = temps_audit::AuditService::new(
            db.clone(),
            Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip)),
        );

        let stored_row = || async {
            settings::Entity::find_by_id(1)
                .one(db.as_ref())
                .await
                .unwrap()
                .expect("the settings row exists after the migration")
                .data
        };
        let migration_audit_rows = || async {
            audit_logs::Entity::find()
                .filter(audit_logs::Column::OperationType.eq("SETTING_MIGRATED_FROM_ENV"))
                .all(db.as_ref())
                .await
                .unwrap()
        };

        for boot in 1..=2 {
            migrate_letsencrypt_mode(Some("staging".to_string()), &config_service, &audit).await;

            let row = stored_row().await;
            assert_eq!(
                row["letsencrypt"]["environment"], "staging",
                "boot {boot}: the setting is stored in the row: {}",
                row["letsencrypt"]
            );
            let handled = row["env_migrations"]["handled"]
                .as_array()
                .unwrap_or_else(|| {
                    panic!(
                        "boot {boot}: the ledger is stored: {}",
                        row["env_migrations"]
                    )
                });
            assert!(
                handled.iter().any(|env| env == LETSENCRYPT_MODE_ENV),
                "boot {boot}: {LETSENCRYPT_MODE_ENV} is recorded as handled: {}",
                row["env_migrations"]
            );

            let audit_rows = migration_audit_rows().await;
            assert_eq!(
                audit_rows.len(),
                1,
                "boot {boot}: exactly one audit row for the migration"
            );
            let audit_row = &audit_rows[0];
            assert_eq!(audit_row.user_id, None, "the server is the actor");
            let data: serde_json::Value = serde_json::from_str(&audit_row.data).unwrap();
            assert_eq!(data["env_var"], LETSENCRYPT_MODE_ENV);
            assert_eq!(data["setting"], "letsencrypt.environment");
            assert!(
                !audit_row.data.contains("staging"),
                "the audit row never carries the value: {}",
                audit_row.data
            );
        }
    }
}
