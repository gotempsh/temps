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
        let request = Request {
            plaintext,
            associated_data: BASE64.encode(associated_data),
        };
        let answer: Answer = match self.transit("encrypt", &request).await? {
            Answered::Yes(answer) => answer,
            Answered::No(status) => return Err(self.refusal("encrypt", status)),
        };
        if !answer.ciphertext.starts_with("vault:v") {
            return Err(unusable("the encrypted key has another format"));
        }
        Ok(answer.ciphertext)
    }

    async fn decrypt(
        &self,
        ciphertext: &str,
        associated_data: &[u8],
    ) -> Result<Answered<Zeroizing<String>>, KeyProviderError> {
        #[derive(Serialize)]
        struct Request<'a> {
            ciphertext: &'a str,
            associated_data: String,
        }
        #[derive(Deserialize)]
        struct Answer {
            plaintext: Zeroizing<String>,
        }
        let request = Request {
            ciphertext,
            associated_data: BASE64.encode(associated_data),
        };
        Ok(match self.transit::<Answer>("decrypt", &request).await? {
            Answered::Yes(answer) => Answered::Yes(answer.plaintext),
            Answered::No(status) => Answered::No(status),
        })
    }

    /// `operation` with the transit key. A token that stopped working is
    /// replaced once.
    async fn transit<T: DeserializeOwned>(
        &self,
        operation: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<Answered<T>, KeyProviderError> {
        #[derive(Deserialize)]
        struct Answer<T> {
            data: T,
        }
        let path = format!("{}/{operation}/{}", self.mount, self.key);
        let token = self.token().await?;
        let mut status = match self.call(&path, Some(&token), body).await? {
            Answered::Yes(Answer { data }) => return Ok(Answered::Yes(data)),
            Answered::No(status) => status,
        };
        if status == StatusCode::FORBIDDEN && self.forget(&token).await {
            let token = self.token().await?;
            status = match self.call(&path, Some(&token), body).await? {
                Answered::Yes(Answer { data }) => return Ok(Answered::Yes(data)),
                Answered::No(status) => status,
            };
        }
        Ok(Answered::No(status))
    }

    /// Why `operation` was refused, from the status alone.
    fn refusal(&self, operation: &str, status: StatusCode) -> KeyProviderError {
        let path = format!("{}/{operation}/{}", self.mount, self.key);
        refused(match status {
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
        })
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
        // A standby that cannot forward a request to the active node, which it
        // may once there is one again. The credential does not go elsewhere.
        if status == StatusCode::TEMPORARY_REDIRECT {
            return Err(unavailable(
                "it redirected to another node (status 307), which is not followed: 'address' must \
                 be the active node, or one that forwards to it",
            ));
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
        match self.decrypt(&ciphertext, &other).await? {
            // What transit answers when a value does not open. Any other refusal
            // is about the credential or the path and shows nothing.
            Answered::No(StatusCode::BAD_REQUEST) => Ok(WrappedKey::new(ciphertext)),
            Answered::No(status) => Err(self.refusal("decrypt", status)),
            Answered::Yes(_) => Err(unusable(format!(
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
        let bound_to = binding.associated_data();
        let plaintext = match self.decrypt(wrapped.as_str(), &bound_to).await? {
            Answered::Yes(plaintext) => plaintext,
            Answered::No(status) => return Err(self.refusal("decrypt", status)),
        };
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
mod tests {
    use super::*;
    use serde_json::json;
    use temps_core::data_keys::{KeyId, KeyPurpose};
    use temps_core::key_provider::InstallationId;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "sentinel-token";

    fn binding(key_id: &str) -> KeyBinding {
        KeyBinding::new(
            InstallationId::parse("installation-1").unwrap(),
            KeyId::parse(key_id).unwrap(),
            KeyPurpose::Certificates,
        )
    }

    fn write_credential(directory: &Path, name: &str, value: &str, mode: u32) {
        let path = directory.join(name);
        // An earlier one may be read-only.
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, value).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    fn settings(directory: &Path, values: serde_json::Value) -> KeyProviderSettings {
        let serde_json::Value::Object(values) = values else {
            panic!("settings are an object");
        };
        KeyProviderSettings::new(values, directory)
    }

    /// A provider for `address` with a token in a file, and the file's directory.
    fn with_token(address: &str) -> (VaultKeyProvider, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        write_credential(directory.path(), "token", &format!("{TOKEN}\n"), 0o600);
        let provider = VaultKeyProvider::new(&settings(
            directory.path(),
            json!({"address": address, "key": "temps", "token_file": "token"}),
        ))
        .expect("valid settings");
        (provider, directory)
    }

    fn rejected(values: serde_json::Value) -> String {
        let directory = tempfile::tempdir().unwrap();
        match VaultKeyProvider::new(&settings(directory.path(), values)) {
            Err(error @ KeyProviderError::InvalidSettings { .. }) => error.to_string(),
            Err(error) => panic!("another error: {error}"),
            Ok(provider) => panic!("accepted: {provider:?}"),
        }
    }

    #[test]
    fn the_credential_only_goes_over_tls_or_to_this_machine() {
        for address in [
            "http://vault.internal:8200",
            "http://10.0.0.5:8200",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "ftp://vault.internal",
            "vault.internal:8200",
            "https://user:secret@vault.internal",
            "https://vault.internal/v1",
            "https://vault.internal/?x=1",
            "not a url",
        ] {
            let message = rejected(json!({"address": address, "key": "k", "token_file": "t"}));
            assert!(message.contains("'address'"), "{address}: {message}");
            assert!(!message.contains("secret"), "{message}");
        }
        // Private addresses are what a Vault usually has.
        for address in [
            "https://vault.internal:8200",
            "https://10.0.0.5:8200/",
            "https://[fd00::1]:8200",
            "http://127.0.0.1:8200",
            "http://[::1]:8200",
            "http://localhost:8200",
        ] {
            parse_address(address).unwrap_or_else(|error| panic!("{address}: {error}"));
        }
    }

    #[test]
    fn settings_that_cannot_be_meant_are_refused() {
        let address = "https://vault.internal";
        for (values, says) in [
            (json!({"address": address, "key": "k"}), "either"),
            (
                json!({"address": address, "key": "k", "token_file": "t",
                   "app_role": {"role_id": "r", "secret_id_file": "s"}}),
                "either",
            ),
            (
                json!({"address": address, "key": "../sys/seal", "token_file": "t"}),
                "'key'",
            ),
            (
                json!({"address": address, "key": "..", "token_file": "t"}),
                "'key'",
            ),
            (
                json!({"address": address, "key": "k?x", "token_file": "t"}),
                "'key'",
            ),
            (
                json!({"address": address, "key": "k", "mount": "a/../../sys", "token_file": "t"}),
                "'mount'",
            ),
            (
                json!({"address": address, "key": "k", "token": "hvs.x"}),
                "token",
            ),
            (
                json!({"address": address, "key": "k", "token_file": "t", "ca_file": "missing"}),
                "'ca_file'",
            ),
        ] {
            let message = rejected(values);
            assert!(message.contains(says), "{says}: {message}");
            assert!(!message.contains("hvs.x"), "{message}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_other_users_can_read_is_not_used() {
        let directory = tempfile::tempdir().unwrap();
        for (mode, accepted) in [(0o600, true), (0o400, true), (0o640, false), (0o604, false)] {
            write_credential(directory.path(), "token", TOKEN, mode);
            let read = read_credential("token_file", &directory.path().join("token"));
            assert_eq!(read.is_ok(), accepted, "{mode:o}");
            if let Err(error) = read {
                assert!(error.to_string().contains("chmod 600"), "{error}");
                assert!(!error.to_string().contains(TOKEN), "{error}");
            }
        }
        write_credential(directory.path(), "empty", " \n", 0o600);
        for name in ["empty", "missing", "."] {
            assert!(read_credential("token_file", &directory.path().join(name)).is_err());
        }
        write_credential(directory.path(), "long", &"x".repeat(9000), 0o600);
        assert!(read_credential("token_file", &directory.path().join("long")).is_err());
    }

    async fn answers(status: u16, body: serde_json::Value) -> KeyProviderError {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        let (provider, _directory) = with_token(&server.uri());
        provider
            .unwrap(&WrappedKey::new("vault:v1:x"), &binding("k1"))
            .await
            .expect_err("no key was given")
    }

    #[tokio::test]
    async fn an_answer_is_told_apart_and_its_body_never_repeated() {
        let body = json!({"errors": ["sentinel-body"]});
        for (status, temporary) in [
            (400, false),
            (403, false),
            (404, false),
            (412, true),
            (429, true),
            (473, true),
            (500, true),
            (502, true),
            (503, true),
        ] {
            let error = answers(status, body.clone()).await;
            assert_eq!(error.is_temporary(), temporary, "{status}: {error}");
            assert!(
                temporary || matches!(error, KeyProviderError::Refused { .. }),
                "{status}: {error}"
            );
            let shown = format!("{error} {error:?}");
            assert!(!shown.contains("sentinel"), "{shown}");
        }
        for body in [
            body,
            json!({"data": {"plaintext": 5, "note": "sentinel-body"}}),
            json!({"data": {"plaintext": "sentinel-body"}}),
            json!({"data": {"plaintext": BASE64.encode(b"too short")}}),
            json!({"data": {"plaintext": "x".repeat(RESPONSE_LIMIT)}}),
        ] {
            let error = answers(200, body).await;
            assert!(
                matches!(error, KeyProviderError::InvalidAnswer { .. }),
                "{error}"
            );
            assert!(
                !format!("{error} {error:?}").contains("sentinel"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let elsewhere = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", elsewhere.uri()))
            .mount(&server)
            .await;
        let (provider, _directory) = with_token(&server.uri());
        let error = provider
            .unwrap(&WrappedKey::new("vault:v1:x"), &binding("k1"))
            .await
            .expect_err("no key was given");
        assert!(
            matches!(error, KeyProviderError::Unavailable { .. }),
            "a standby redirects while it cannot forward: {error}"
        );
        assert!(error.to_string().contains("redirected"), "{error}");
    }

    #[tokio::test]
    async fn a_vault_nobody_answers_for_is_unavailable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let (provider, _directory) = with_token(&format!("http://{address}"));
        let error = provider
            .wrap(&DataKey::generate().unwrap(), &binding("k1"))
            .await
            .expect_err("nobody is there");
        assert!(error.is_temporary(), "{error}");
        assert!(error.to_string().contains(&address.to_string()), "{error}");
    }

    /// A Vault that does not know `associated_data` ignores it: the wrapped key
    /// would open in every row and installation.
    #[tokio::test]
    async fn a_key_that_would_not_be_bound_is_not_stored() {
        let server = MockServer::start().await;
        let key = DataKey::generate().unwrap();
        Mock::given(path("/v1/transit/encrypt/temps"))
            .and(header("X-Vault-Token", TOKEN))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": {"ciphertext": "vault:v1:sealed"}})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/v1/transit/decrypt/temps"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": {"plaintext": BASE64.encode(key.expose())}})),
            )
            .mount(&server)
            .await;
        let (provider, _directory) = with_token(&server.uri());
        let error = provider.wrap(&key, &binding("k1")).await.err().unwrap();
        assert!(error.to_string().contains("aes256-gcm96"), "{error}");
    }

    /// Such a refusal does not come from the binding, so it proves nothing.
    #[tokio::test]
    async fn a_refusal_for_another_reason_does_not_show_that_a_key_is_bound() {
        for status in [403, 404] {
            let server = MockServer::start().await;
            Mock::given(path("/v1/transit/encrypt/temps"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"data": {"ciphertext": "vault:v1:sealed"}})),
                )
                .mount(&server)
                .await;
            Mock::given(path("/v1/transit/decrypt/temps"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let (provider, _directory) = with_token(&server.uri());
            let error = provider
                .wrap(&DataKey::generate().unwrap(), &binding("k1"))
                .await
                .err()
                .unwrap();
            assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");
            assert!(
                error.to_string().contains("transit/decrypt/temps"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn an_expired_login_is_renewed_once() {
        let server = MockServer::start().await;
        let login = |token: &str| {
            ResponseTemplate::new(200).set_body_json(json!({"auth": {"client_token": token}}))
        };
        let credential = || body_partial_json(json!({"role_id": "role", "secret_id": "secret-id"}));
        Mock::given(path("/v1/auth/approle/login"))
            .and(credential())
            .respond_with(login("first"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/auth/approle/login"))
            .and(credential())
            .respond_with(login("second"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/transit/decrypt/temps"))
            .and(header("X-Vault-Token", "first"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let key = DataKey::generate().unwrap();
        Mock::given(path("/v1/transit/decrypt/temps"))
            .and(header("X-Vault-Token", "second"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": {"plaintext": BASE64.encode(key.expose())}})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let directory = tempfile::tempdir().unwrap();
        write_credential(directory.path(), "secret", "secret-id", 0o600);
        let provider = VaultKeyProvider::new(&settings(
            directory.path(),
            json!({"address": server.uri(), "key": "temps",
               "app_role": {"role_id": "role", "secret_id_file": "secret"}}),
        ))
        .unwrap();
        for _ in 0..2 {
            let opened = provider
                .unwrap(&WrappedKey::new("vault:v1:x"), &binding("k1"))
                .await
                .expect("the new login works");
            assert!(opened.is_same_as(&key));
        }
    }

    /// Against a real Vault in development mode; skipped without Docker.
    #[tokio::test]
    async fn a_real_vault_wraps_and_unwraps_and_keeps_bindings_apart() {
        use temps_test_containers::TestContainerExt;
        use testcontainers::core::{IntoContainerPort, WaitFor};
        use testcontainers::runners::AsyncRunner;
        use testcontainers::{GenericImage, ImageExt};

        const ROOT: &str = "root-for-this-test";
        let request = GenericImage::new("hashicorp/vault", "1.20")
            .with_exposed_port(8200.tcp())
            .with_wait_for(WaitFor::message_on_stdout("Development mode should NOT"))
            .with_env_var("VAULT_DEV_ROOT_TOKEN_ID", ROOT)
            .with_env_var("SKIP_SETCAP", "true")
            .with_test_labels();
        let docker = testcontainers::core::client::docker_client_instance().await;
        if !matches!(&docker, Ok(docker) if docker.ping().await.is_ok()) {
            println!("Skipping: Docker is not available");
            return;
        }
        let vault = request.start().await.expect("Vault starts");
        let port = vault.get_host_port_ipv4(8200).await.expect("its port");
        let address = format!("http://127.0.0.1:{port}");
        let http = reqwest::Client::new();
        let admin = |verb: Method, path: &str, body: serde_json::Value| {
            let request = http
                .request(verb, format!("{address}/v1/{path}"))
                .header("X-Vault-Token", ROOT)
                .json(&body);
            async move {
                let response = request.send().await.expect("Vault answers");
                assert!(response.status().is_success(), "{}", response.status());
                response.json::<serde_json::Value>().await.ok()
            }
        };
        let post = |path: &'static str, body| admin(Method::POST, path, body);
        post("sys/mounts/transit", json!({"type": "transit"})).await;
        post("transit/keys/temps", json!({"type": "aes256-gcm96"})).await;
        post("transit/keys/unbound", json!({"type": "rsa-2048"})).await;
        // What the documentation tells an administrator to allow, and no more.
        post(
            "sys/policies/acl/temps",
            json!({"policy": "path \"transit/encrypt/temps\" { capabilities = [\"update\"] }\n\
                          path \"transit/decrypt/temps\" { capabilities = [\"update\"] }"}),
        )
        .await;
        post("sys/auth/approle", json!({"type": "approle"})).await;
        post(
            "auth/approle/role/temps",
            json!({"token_policies": "temps", "token_ttl": "2s"}),
        )
        .await;
        let role_id = admin(Method::GET, "auth/approle/role/temps/role-id", json!({}))
            .await
            .unwrap()["data"]["role_id"]
            .as_str()
            .unwrap()
            .to_string();
        let secret_id = post("auth/approle/role/temps/secret-id", json!({}))
            .await
            .unwrap()["data"]["secret_id"]
            .as_str()
            .unwrap()
            .to_string();

        let directory = tempfile::tempdir().unwrap();
        write_credential(directory.path(), "secret-id", &secret_id, 0o600);
        write_credential(directory.path(), "root", ROOT, 0o600);
        let role = json!({"role_id": role_id, "secret_id_file": "secret-id"});
        let provider = |key: &str| {
            VaultKeyProvider::new(&settings(
                directory.path(),
                json!({"address": address, "key": key, "app_role": role}),
            ))
            .unwrap()
        };
        let by_role = provider("temps");
        assert_eq!(by_role.key_ref().as_str(), "vault:transit/temps");
        let key = DataKey::generate().unwrap();
        let wrapped = by_role.wrap(&key, &binding("k1")).await.expect("wrapped");
        let opened = by_role
            .unwrap(&wrapped, &binding("k1"))
            .await
            .expect("open");
        assert!(opened.is_same_as(&key));
        let error = by_role
            .unwrap(&wrapped, &binding("k2"))
            .await
            .err()
            .unwrap();
        assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");

        // After the key was rotated in Vault, and the login has expired.
        post("transit/keys/temps/rotate", json!({})).await;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let opened = by_role
            .unwrap(&wrapped, &binding("k1"))
            .await
            .expect("open");
        assert!(opened.is_same_as(&key));
        let newer = by_role.wrap(&key, &binding("k1")).await.expect("wrapped");
        assert!(newer.as_str().starts_with("vault:v2:"));

        // A key the policy does not name, and a wrong credential.
        let error = provider("other")
            .wrap(&key, &binding("k1"))
            .await
            .err()
            .unwrap();
        assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");
        let (stranger, _token) = with_token(&address);
        let error = stranger.wrap(&key, &binding("k1")).await.err().unwrap();
        assert!(matches!(error, KeyProviderError::Refused { .. }), "{error}");
        assert!(!error.to_string().contains(TOKEN), "{error}");

        // A type of key that authenticates nothing besides the value.
        let unbound = VaultKeyProvider::new(&settings(
            directory.path(),
            json!({"address": address, "key": "unbound", "token_file": "root"}),
        ))
        .unwrap();
        assert!(unbound.wrap(&key, &binding("k1")).await.is_err());

        // Sealed: it comes back once somebody opens it.
        let response = http
            .put(format!("{address}/v1/sys/seal"))
            .header("X-Vault-Token", ROOT)
            .send()
            .await
            .expect("Vault answers");
        assert!(response.status().is_success());
        let error = by_role
            .unwrap(&wrapped, &binding("k1"))
            .await
            .err()
            .unwrap();
        assert!(error.is_temporary(), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_belongs_to_the_servers_user_or_to_root() {
        for (owner, user, accepted) in [
            (1000, 1000, true),
            (0, 1000, true),
            (0, 0, true),
            (1000, 0, false),
            (1001, 1000, false),
        ] {
            assert_eq!(may_own(owner, user), accepted, "{owner} {user}");
        }
    }

    /// A Vault on `localhost` with a certificate from `authority`, that gives `key`
    /// to whoever asks over TLS. Its address.
    fn vault_with_certificate(
        authority: &temps_core::node_pki::ClusterCa,
        key: &DataKey,
    ) -> String {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use std::io::Write;

        let names = ["localhost".to_string()];
        let request = temps_core::node_pki::generate_node_keypair_csr("vault", &names).unwrap();
        let signed = temps_core::node_pki::sign_node_csr(
            &authority.cert_pem,
            &authority.key_pem,
            &request.csr_pem,
            &names,
        )
        .unwrap();
        let chain: Vec<CertificateDer> = rustls_pemfile::certs(&mut signed.cert_pem.as_bytes())
            .collect::<Result<_, _>>()
            .unwrap();
        let private: PrivateKeyDer = rustls_pemfile::private_key(&mut request.key_pem.as_bytes())
            .unwrap()
            .unwrap();
        let tls =
            Arc::new(
                rustls::ServerConfig::builder_with_provider(
                    temps_core::tls_provider::crypto_provider(),
                )
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain, private)
                .unwrap(),
            );
        let body = json!({"data": {"plaintext": BASE64.encode(key.expose())}}).to_string();
        let answer = format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut connection = rustls::ServerConnection::new(tls.clone()).unwrap();
                let mut stream = rustls::Stream::new(&mut connection, &mut stream);
                // A client that does not trust the certificate ends it here.
                if stream.read(&mut [0; 4096]).is_ok() {
                    let _ = stream.write_all(answer.as_bytes());
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
            }
        });
        format!("https://localhost:{port}")
    }

    #[tokio::test]
    async fn only_the_authorities_in_the_ca_file_can_vouch_for_vault() {
        let authority = temps_core::node_pki::generate_cluster_ca().unwrap();
        let other = temps_core::node_pki::generate_cluster_ca().unwrap();
        let key = DataKey::generate().unwrap();
        let address = vault_with_certificate(&authority, &key);
        let directory = tempfile::tempdir().unwrap();
        write_credential(directory.path(), "token", TOKEN, 0o600);
        std::fs::write(directory.path().join("right.pem"), &authority.cert_pem).unwrap();
        std::fs::write(directory.path().join("other.pem"), &other.cert_pem).unwrap();
        std::fs::write(directory.path().join("empty.pem"), "no certificate").unwrap();

        let provider = |ca_file: Option<&str>| {
            let mut values = json!({"address": address, "key": "temps", "token_file": "token"});
            if let Some(ca_file) = ca_file {
                values["ca_file"] = json!(ca_file);
            }
            VaultKeyProvider::new(&settings(directory.path(), values))
        };
        let wrapped = WrappedKey::new("vault:v1:x");
        let opened = provider(Some("right.pem"))
            .unwrap()
            .unwrap(&wrapped, &binding("k1"))
            .await
            .expect("the authority is trusted");
        assert_eq!(opened.expose(), key.expose());
        for ca_file in [Some("other.pem"), None] {
            let error = provider(ca_file)
                .unwrap()
                .unwrap(&wrapped, &binding("k1"))
                .await
                .expect_err("the authority is not trusted");
            assert!(
                matches!(&error, KeyProviderError::Unavailable { .. })
                    && error.to_string().contains("certificate"),
                "{error}"
            );
        }
        let error = provider(Some("empty.pem")).unwrap_err().to_string();
        assert!(error.contains("no certificate"), "{error}");
    }
}
