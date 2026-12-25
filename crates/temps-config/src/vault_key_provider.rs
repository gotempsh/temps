// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `vault` key provider: a key of HashiCorp Vault's transit engine wraps
//! the data keys (ADR-141). OpenBao has the same API.
//!
//! ```toml
//! version = 1
//! provider = "vault"
//!
//! [settings]
//! address = "https://vault.internal:8200"
//! key = "temps"
//! # Defaults to the certificate authorities of this machine.
//! ca_file = "vault-ca.pem"
//! # Either this:
//! token_file = "vault-token"
//! # or this:
//! [settings.app_role]
//! role_id = "0a1b2c3d-..."
//! secret_id_file = "vault-secret-id"
//! ```
//!
//! The credential is only ever in a file this server's user alone can read: not
//! in the settings, the database, an environment variable, a log or an error.
//! What Vault answers is not repeated in an error either.

use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use temps_core::data_keys::DataKey;
use temps_core::key_provider::{
    KeyBinding, KeyProvider, KeyProviderError, KeyProviderFactory, KeyProviderSettings, KeyRef,
    WrappedKey,
};
use tokio::sync::Mutex;
use url::{Host, Url};
use zeroize::Zeroizing;

pub const VAULT_KEY_PROVIDER: &str = "vault";

/// For one request, from connecting to the last byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A wrapped key is some hundred bytes.
const RESPONSE_LIMIT: usize = 64 * 1024;
const CREDENTIAL_LIMIT: u64 = 8 * 1024;
const CA_LIMIT: u64 = 1024 * 1024;

pub struct VaultKeyProviderFactory;

#[async_trait]
impl KeyProviderFactory for VaultKeyProviderFactory {
    fn name(&self) -> &str {
        VAULT_KEY_PROVIDER
    }

    async fn build(
        &self,
        settings: &KeyProviderSettings,
    ) -> Result<Arc<dyn KeyProvider>, KeyProviderError> {
        Ok(Arc::new(VaultKeyProvider::new(settings)?))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    address: String,
    key: String,
    #[serde(default = "default_mount")]
    mount: String,
    namespace: Option<String>,
    ca_file: Option<PathBuf>,
    token_file: Option<PathBuf>,
    app_role: Option<AppRoleSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppRoleSettings {
    role_id: String,
    secret_id_file: PathBuf,
    #[serde(default = "default_app_role_mount")]
    mount: String,
}

fn default_mount() -> String {
    "transit".to_string()
}

fn default_app_role_mount() -> String {
    "approle".to_string()
}

enum Credential {
    /// Read again for every call, so whatever renews the token only has to
    /// replace the file.
    Token { file: PathBuf },
    AppRole {
        role_id: String,
        secret_id_file: PathBuf,
        mount: String,
        /// The token of the last login.
        token: Mutex<Option<Zeroizing<String>>>,
    },
}

pub struct VaultKeyProvider {
    client: reqwest::Client,
    address: Url,
    mount: String,
    key: String,
    namespace: Option<String>,
    credential: Credential,
    key_ref: KeyRef,
}

impl fmt::Debug for VaultKeyProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultKeyProvider")
            .field("address", &self.address.as_str())
            .field("key_ref", &self.key_ref)
            .finish_non_exhaustive()
    }
}

fn invalid(reason: impl Into<String>) -> KeyProviderError {
    KeyProviderError::InvalidSettings {
        provider: VAULT_KEY_PROVIDER.to_string(),
        reason: reason.into(),
    }
}

fn unavailable(reason: impl Into<String>) -> KeyProviderError {
    KeyProviderError::Unavailable {
        provider: VAULT_KEY_PROVIDER.to_string(),
        reason: reason.into(),
    }
}

fn refused(reason: impl Into<String>) -> KeyProviderError {
    KeyProviderError::Refused {
        provider: VAULT_KEY_PROVIDER.to_string(),
        reason: reason.into(),
    }
}

fn unusable(reason: impl Into<String>) -> KeyProviderError {
    KeyProviderError::InvalidAnswer {
        provider: VAULT_KEY_PROVIDER.to_string(),
        reason: reason.into(),
    }
}

impl VaultKeyProvider {
    pub fn new(settings: &KeyProviderSettings) -> Result<Self, KeyProviderError> {
        let given: Settings = settings.parse(VAULT_KEY_PROVIDER)?;
        let address = parse_address(&given.address)?;
        let mount = mount_path("mount", &given.mount)?;
        if !is_name(&given.key) {
            return Err(invalid(
                "'key' is not the name of a transit key: use letters, digits, '-', '_' and '.'",
            ));
        }
        let credential = match (given.token_file, given.app_role) {
            (Some(file), None) => Credential::Token {
                file: settings.resolve_path(&file),
            },
            (None, Some(role)) => Credential::AppRole {
                role_id: role.role_id,
                secret_id_file: settings.resolve_path(&role.secret_id_file),
                mount: mount_path("app_role.mount", &role.mount)?,
                token: Mutex::new(None),
            },
            (Some(_), Some(_)) | (None, None) => {
                return Err(invalid(
                    "give either 'token_file' or '[settings.app_role]' as the credential",
                ))
            }
        };

        let mut client = temps_core::http_client::client_builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(REQUEST_TIMEOUT)
            // The credential goes to the configured address and nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .https_only(address.scheme() == "https");
        if let Some(file) = given.ca_file {
            let path = settings.resolve_path(&file);
            let tls = trust_only(&path)
                .map_err(|reason| invalid(format!("'ca_file' {}: {reason}", path.display())))?;
            client = client.use_preconfigured_tls(tls);
        }
        let client = client
            .build()
            .map_err(|error| invalid(format!("no connection can be set up: {error}")))?;
        let key_ref = KeyRef::new(VAULT_KEY_PROVIDER, &format!("{mount}/{}", given.key));
        Ok(Self {
            client,
            address,
            mount,
            key: given.key,
            namespace: given.namespace,
            credential,
            key_ref,
        })
    }

    async fn encrypt(
        &self,
        plaintext: &str,
        associated_data: &[u8],
    ) -> Result<String, KeyProviderError> {
        #[derive(Serialize)]
        struct Request<'a> {
            plaintext: &'a str,
            associated_data: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            ciphertext: String,
        }
        let answer: Answer = self
            .transit(
                "encrypt",
                &Request {
                    plaintext,
                    associated_data: BASE64.encode(associated_data),
                },
            )
            .await?;
        if !answer.ciphertext.starts_with("vault:v") {
            return Err(unusable("the encrypted key has another format"));
        }
        Ok(answer.ciphertext)
    }

    async fn decrypt(
        &self,
        ciphertext: &str,
        associated_data: &[u8],
    ) -> Result<Zeroizing<String>, KeyProviderError> {
        #[derive(Serialize)]
        struct Request<'a> {
            ciphertext: &'a str,
            associated_data: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            plaintext: Zeroizing<String>,
        }
        let answer: Answer = self
            .transit(
                "decrypt",
                &Request {
                    ciphertext,
                    associated_data: BASE64.encode(associated_data),
                },
            )
            .await?;
        Ok(answer.plaintext)
    }

    /// `operation` with the transit key. A token that stopped working is
    /// replaced once.
    async fn transit<T: DeserializeOwned>(
        &self,
        operation: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<T, KeyProviderError> {
        #[derive(Deserialize)]
        struct Answer<T> {
            data: T,
        }
        let path = format!("{}/{operation}/{}", self.mount, self.key);
        let token = self.token().await?;
        let mut status = match self.call(&path, Some(&token), body).await? {
            Answered::Yes(Answer { data }) => return Ok(data),
            Answered::No(status) => status,
        };
        if status == StatusCode::FORBIDDEN && self.forget(&token).await {
            let token = self.token().await?;
            status = match self.call(&path, Some(&token), body).await? {
                Answered::Yes(Answer { data }) => return Ok(data),
                Answered::No(status) => status,
            };
        }
        Err(refused(match status {
            StatusCode::FORBIDDEN => format!(
                "the credential is not accepted, or its policy does not allow 'update' on {path}"
            ),
            StatusCode::NOT_FOUND => {
                format!(
                    "there is no transit engine at {}, or no key {path}",
                    self.mount
                )
            }
            status => format!(
                "it answered {path} with status {}: the key does not exist or cannot be used for \
                 this, or the wrapped key belongs to another key or installation",
                status.as_u16()
            ),
        }))
    }

    async fn token(&self) -> Result<Zeroizing<String>, KeyProviderError> {
        match &self.credential {
            Credential::Token { file } => read_credential("token_file", file),
            Credential::AppRole {
                role_id,
                secret_id_file,
                mount,
                token,
            } => {
                let mut token = token.lock().await;
                if let Some(token) = token.as_ref() {
                    return Ok(token.clone());
                }
                let secret_id = read_credential("app_role.secret_id_file", secret_id_file)?;
                let new = self.log_in(mount, role_id, &secret_id).await?;
                *token = Some(new.clone());
                Ok(new)
            }
        }
    }

    /// Forget a token Vault did not accept; whether another can be had.
    async fn forget(&self, refused: &str) -> bool {
        match &self.credential {
            Credential::Token { .. } => false,
            Credential::AppRole { token, .. } => {
                let mut token = token.lock().await;
                if token
                    .as_ref()
                    .is_some_and(|token| token.as_str() == refused)
                {
                    *token = None;
                }
                true
            }
        }
    }

    async fn log_in(
        &self,
        mount: &str,
        role_id: &str,
        secret_id: &str,
    ) -> Result<Zeroizing<String>, KeyProviderError> {
        #[derive(Serialize)]
        struct Request<'a> {
            role_id: &'a str,
            secret_id: &'a str,
        }
        #[derive(Deserialize)]
        struct Answer {
            auth: Auth,
        }
        #[derive(Deserialize)]
        struct Auth {
            client_token: Zeroizing<String>,
        }
        let path = format!("auth/{mount}/login");
        let answered = self
            .call::<Answer>(&path, None, &Request { role_id, secret_id })
            .await?;
        match answered {
            Answered::Yes(answer) => Ok(answer.auth.client_token),
            Answered::No(status) => Err(refused(format!(
                "the AppRole login at {path} was not accepted (status {})",
                status.as_u16()
            ))),
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        path: &str,
        token: Option<&str>,
        body: &(impl Serialize + Sync),
    ) -> Result<Answered<T>, KeyProviderError> {
        let url = self
            .address
            .join(&format!("v1/{path}"))
            .map_err(|error| invalid(format!("no request can be made to {path}: {error}")))?;
        let mut request = self
            .client
            .request(Method::POST, url)
            .header("X-Vault-Request", "true")
            .json(body);
        if let Some(token) = token {
            let mut value = reqwest::header::HeaderValue::from_str(token)
                .map_err(|_| refused("the token contains characters no token has"))?;
            value.set_sensitive(true);
            request = request.header("X-Vault-Token", value);
        }
        if let Some(namespace) = &self.namespace {
            request = request.header("X-Vault-Namespace", namespace);
        }
        let mut response = request
            .send()
            .await
            .map_err(|error| self.no_answer(&error))?;
        let status = response.status();
        if status.is_server_error()
            // Standby and performance standby nodes, overload, and a node that
            // has not caught up yet.
            || matches!(status.as_u16(), 412 | 429 | 472 | 473)
        {
            return Err(unavailable(match status {
                StatusCode::SERVICE_UNAVAILABLE => {
                    "it is sealed or in maintenance (status 503)".to_string()
                }
                status => format!("it answered with status {}", status.as_u16()),
            }));
        }
        if status.is_client_error() {
            return Ok(Answered::No(status));
        }
        if !status.is_success() {
            return Err(unusable(format!(
                "it answered with status {}, which no Vault does here: check 'address'",
                status.as_u16()
            )));
        }

        let mut received = Zeroizing::new(Vec::new());
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.no_answer(&error))?
        {
            if received.len() + chunk.len() > RESPONSE_LIMIT {
                return Err(unusable("the answer is too long"));
            }
            received.extend_from_slice(&chunk);
        }
        // Without serde's reason, which can repeat what it read.
        serde_json::from_slice(&received)
            .map(Answered::Yes)
            .map_err(|_| unusable("the answer is not what Vault answers here"))
    }

    fn no_answer(&self, error: &reqwest::Error) -> KeyProviderError {
        let address = self.address.origin().ascii_serialization();
        if error.is_timeout() {
            return unavailable(format!(
                "no answer from {address} within {} seconds",
                REQUEST_TIMEOUT.as_secs()
            ));
        }
        // The innermost error says what happened: refused, no route, unknown
        // name, a certificate that is not trusted.
        let mut cause: &dyn std::error::Error = error;
        while let Some(source) = cause.source() {
            cause = source;
        }
        unavailable(format!("no connection to {address}: {cause}"))
    }
}

enum Answered<T> {
    Yes(T),
    No(StatusCode),
}

#[async_trait]
impl KeyProvider for VaultKeyProvider {
    fn key_ref(&self) -> &KeyRef {
        &self.key_ref
    }

    async fn wrap(
        &self,
        key: &DataKey,
        binding: &KeyBinding,
    ) -> Result<WrappedKey, KeyProviderError> {
        let plaintext = Zeroizing::new(BASE64.encode(key.expose()));
        let bound_to = binding.associated_data();
        let ciphertext = self.encrypt(&plaintext, &bound_to).await?;
        // A release that does not know `associated_data`, and a type of key that
        // has none, would ignore it without a word.
        let mut other = bound_to;
        other.push(b'x');
        match self.decrypt(&ciphertext, &other).await {
            Err(KeyProviderError::Refused { .. }) => Ok(WrappedKey::new(ciphertext)),
            Err(error) => Err(error),
            Ok(_) => Err(unusable(format!(
                "{} does not bind what it encrypts to its associated data: use a transit key of \
                 type aes256-gcm96 on a release that supports 'associated_data'",
                self.key_ref
            ))),
        }
    }

    async fn unwrap(
        &self,
        wrapped: &WrappedKey,
        binding: &KeyBinding,
    ) -> Result<DataKey, KeyProviderError> {
        let plaintext = self
            .decrypt(wrapped.as_str(), &binding.associated_data())
            .await?;
        let not_a_key = || unusable("what it decrypted is not a data key");
        let bytes = Zeroizing::new(BASE64.decode(&*plaintext).map_err(|_| not_a_key())?);
        let key = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| not_a_key())?;
        Ok(DataKey::from_bytes(key))
    }
}

/// An address the credential and the keys may be sent to: over TLS, or to this
/// machine.
fn parse_address(address: &str) -> Result<Url, KeyProviderError> {
    let url =
        Url::parse(address).map_err(|error| invalid(format!("'address' is not a URL: {error}")))?;
    let is_this_machine = match url.host() {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => return Err(invalid("'address' names no host")),
    };
    match url.scheme() {
        "https" => {}
        "http" if is_this_machine => {}
        "http" => {
            return Err(invalid(
                "'address' must start with https://: without TLS anybody on the way could read \
                 the credential and the keys. http:// is only for a Vault on this machine",
            ))
        }
        _ => return Err(invalid("'address' must start with https://")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            "'address' must not contain a credential: use 'token_file' or 'app_role'",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() || url.path() != "/" {
        return Err(invalid(
            "'address' must end after the host and port: the engine's path goes into 'mount'",
        ));
    }
    Ok(url)
}

/// TLS that trusts the authorities in `path` alone: another one must not be able
/// to vouch for Vault.
fn trust_only(path: &Path) -> Result<rustls::ClientConfig, String> {
    let pem = read_file(path, CA_LIMIT, Readers::Anyone)?;
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls_pemfile::certs(&mut pem.as_bytes()) {
        certificate
            .map_err(|error| error.to_string())
            .and_then(|certificate| roots.add(certificate).map_err(|error| error.to_string()))
            .map_err(|error| format!("holds a certificate that cannot be used: {error}"))?;
    }
    if roots.is_empty() {
        return Err("holds no certificate in PEM format".to_string());
    }
    let provider = temps_core::tls_provider::crypto_provider();
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("cannot be used for TLS here: {error}"))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

fn is_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().any(|byte| byte != b'.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// `value` without the slashes around it.
fn mount_path(name: &str, value: &str) -> Result<String, KeyProviderError> {
    let path = value.trim_matches('/');
    if path.split('/').all(is_name) {
        Ok(path.to_string())
    } else {
        Err(invalid(format!(
            "'{name}' is not the path of a Vault engine: use letters, digits, '-', '_', '.' and '/'"
        )))
    }
}

/// Who may be able to read a file besides the user of this process.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Readers {
    Anyone,
    Nobody,
}

/// The owner of a file can always read it. Root can read every file anyway.
#[cfg(unix)]
fn may_own(owner: u32, user: u32) -> bool {
    owner == user || owner == 0
}

fn read_credential(setting: &str, path: &Path) -> Result<Zeroizing<String>, KeyProviderError> {
    let content = read_file(path, CREDENTIAL_LIMIT, Readers::Nobody)
        .map_err(|reason| invalid(format!("'{setting}' {}: {reason}", path.display())))?;
    let credential = content.trim();
    if credential.is_empty() {
        return Err(invalid(format!("'{setting}' {} is empty", path.display())));
    }
    Ok(Zeroizing::new(credential.to_string()))
}

/// The file's text, or why it cannot be used. The checks are made on the opened
/// file, so it cannot be exchanged in between.
fn read_file(path: &Path, limit: u64, readers: Readers) -> Result<Zeroizing<String>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A pipe would otherwise hold the start until somebody writes to it.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("cannot be read: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot be read: {error}"))?;
    if !metadata.is_file() {
        return Err("is not a file".to_string());
    }
    #[cfg(unix)]
    if readers == Readers::Nobody {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` takes nothing, touches no memory and cannot fail.
        let user = unsafe { libc::geteuid() };
        if !may_own(metadata.uid(), user) {
            return Err(format!(
                "belongs to user {}, not to the user this server runs as ({user}): run chown on it",
                metadata.uid()
            ));
        }
        let mode = metadata.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "can be used by other users of this machine (mode {mode:03o}): run chmod 600 on it"
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = readers;
    // One allocation: a buffer that grows leaves copies behind.
    let length = usize::try_from(metadata.len().min(limit)).unwrap_or(0);
    let mut content = Zeroizing::new(String::with_capacity(length + 1));
    file.take(limit + 1)
        .read_to_string(&mut content)
        .map_err(|error| format!("cannot be read: {error}"))?;
    if content.len() as u64 > limit {
        return Err(format!("is longer than {limit} bytes"));
    }
    Ok(content)
}

#[cfg(test)]
mod tests;
