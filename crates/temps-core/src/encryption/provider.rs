// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Key providers: what protects the data keys ([`super::keys`]).
//!
//! A [`KeyProvider`] wraps and unwraps 32-byte data keys, and nothing else. It
//! never sees a stored value. It is called when a process starts and when a
//! data key is added, so no request waits for it; in between, the unwrapped
//! keys are in the memory of the process.
//!
//! Core has the [`LocalKeyProvider`], which wraps with the installation key.
//! A program that starts Temps can add others: implement [`KeyProvider`] and
//! [`KeyProviderFactory`], and register the factory before the server starts
//! (`temps_cli::register_key_provider`). An installation uses it when the key
//! provider file in its data directory names it.
//!
//! See `docs/adr/141-key-providers-protect-the-data-keys.md`.

use super::keys::{open_with, seal_with, DataKey, KeyId, KeyPurpose};
use super::EncryptionError;
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroize::Zeroizing;

/// The provider core always has: the installation key in the data directory, or
/// the injected value.
pub const LOCAL_KEY_PROVIDER: &str = "local";

const PROVIDER_NAME_MAX_LENGTH: usize = 32;
const INSTALLATION_ID_MAX_LENGTH: usize = 64;

/// Names one installation of Temps. Random, stored in its database, not secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationId(String);

impl InstallationId {
    /// `value` as an installation id: lowercase letters, digits and `-`, 64 at
    /// most.
    pub fn parse(value: &str) -> Option<Self> {
        let valid = !value.is_empty()
            && value.len() <= INSTALLATION_ID_MAX_LENGTH
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        valid.then(|| Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InstallationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a wrapped key belongs to. A provider must bind the wrapped key to
/// [`Self::associated_data`], so a wrapped key copied from another
/// installation, another row or another purpose does not open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyBinding {
    installation: InstallationId,
    key_id: KeyId,
    purpose: KeyPurpose,
}

impl KeyBinding {
    pub fn new(installation: InstallationId, key_id: KeyId, purpose: KeyPurpose) -> Self {
        Self {
            installation,
            key_id,
            purpose,
        }
    }

    pub fn installation(&self) -> &InstallationId {
        &self.installation
    }

    pub fn key_id(&self) -> &KeyId {
        &self.key_id
    }

    pub fn purpose(&self) -> KeyPurpose {
        self.purpose
    }

    /// The bytes to authenticate with the wrapped key. The same binding always
    /// gives the same bytes, in every release, and two bindings never give the
    /// same: no part can contain the separator. It is not secret.
    pub fn associated_data(&self) -> Vec<u8> {
        format!(
            "temps/data-key/v1/{}/{}/{}",
            self.installation,
            self.purpose.as_str(),
            self.key_id
        )
        .into_bytes()
    }
}

/// Names the key a provider wraps with, not its content: the provider's name,
/// `:`, and what tells its keys apart (`local:1f2e...`, `vault:transit/temps`).
/// It is stored, logged and shown, and selects which wrapped key is handed to
/// which provider, so it must stay the same as long as that key opens what it
/// wrapped, and hold no secret.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyRef(String);

impl KeyRef {
    pub fn new(provider: &str, key: &str) -> Self {
        Self(format!("{provider}:{key}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name of the provider that holds the key.
    pub fn provider(&self) -> &str {
        self.0.split_once(':').map_or("", |(provider, _)| provider)
    }

    /// Whether the installation key is the key.
    pub fn is_local(&self) -> bool {
        self.provider() == LOCAL_KEY_PROVIDER
    }
}

impl fmt::Display for KeyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A data key sealed by a provider, as stored. Its format is the provider's.
#[derive(Clone, PartialEq, Eq)]
pub struct WrappedKey(String);

impl WrappedKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for WrappedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WrappedKey(***)")
    }
}

/// Why a provider could not do its work. What matters to the caller is whether
/// trying again can help ([`Self::is_temporary`]).
///
/// `reason` is written to logs and shown to administrators: it must never hold
/// key material, a credential, or the body of the provider's answer.
#[derive(Debug, thiserror::Error)]
pub enum KeyProviderError {
    /// No answer, or one that says "not now": the connection failed, the
    /// request timed out, the service is starting, sealed or overloaded.
    /// The only error that is tried again.
    #[error("key provider {provider} is not available: {reason}")]
    Unavailable { provider: String, reason: String },

    /// The provider answered, and the answer is no: the credential is not
    /// accepted or not allowed to use the key, the key does not exist, or the
    /// wrapped key does not belong to this binding. Trying again changes
    /// nothing.
    #[error("key provider {provider} refused: {reason}")]
    Refused { provider: String, reason: String },

    /// The provider answered with something that is no wrapped or unwrapped
    /// key.
    #[error("key provider {provider} gave an answer that cannot be used: {reason}")]
    InvalidAnswer { provider: String, reason: String },

    /// The settings in the key provider file cannot be used.
    #[error("the settings of key provider {provider} are not valid: {reason}")]
    InvalidSettings { provider: String, reason: String },

    /// The installation key did not wrap or unwrap the key.
    #[error("the installation key ({key_ref}) could not {operation} the data key: {source}")]
    Local {
        key_ref: KeyRef,
        operation: &'static str,
        source: EncryptionError,
    },
}

impl KeyProviderError {
    /// Whether the same call can succeed later without anybody changing
    /// something.
    pub fn is_temporary(&self) -> bool {
        match self {
            Self::Unavailable { .. } => true,
            Self::Refused { .. }
            | Self::InvalidAnswer { .. }
            | Self::InvalidSettings { .. }
            | Self::Local { .. } => false,
        }
    }
}

/// Holds the key that protects the data keys.
///
/// Implementations bound every call in time (10 seconds is a good limit) and
/// do not retry: the caller does, when [`KeyProviderError::is_temporary`] says
/// so. Core also gives up on a call that does not return.
#[async_trait]
pub trait KeyProvider: Send + Sync {
    /// The key this provider wraps with, stored next to what it wrapped.
    fn key_ref(&self) -> &KeyRef;

    /// Seal `key`, bound to `binding`'s associated data.
    async fn wrap(
        &self,
        key: &DataKey,
        binding: &KeyBinding,
    ) -> Result<WrappedKey, KeyProviderError>;

    /// Open what [`Self::wrap`] returned for the same binding. With any other
    /// binding this is [`KeyProviderError::Refused`], never a key.
    async fn unwrap(
        &self,
        wrapped: &WrappedKey,
        binding: &KeyBinding,
    ) -> Result<DataKey, KeyProviderError>;
}

/// The provider's part of the key provider file.
#[derive(Clone, Default)]
pub struct KeyProviderSettings {
    values: serde_json::Map<String, serde_json::Value>,
    directory: PathBuf,
}

impl KeyProviderSettings {
    /// `values` as they are in the `[settings]` table of a file in `directory`.
    pub fn new(
        values: serde_json::Map<String, serde_json::Value>,
        directory: impl Into<PathBuf>,
    ) -> Self {
        Self {
            values,
            directory: directory.into(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The settings as `T`. Put `#[serde(deny_unknown_fields)]` on `T`: a
    /// mistyped name then stops the start instead of being ignored.
    pub fn parse<T: serde::de::DeserializeOwned>(
        &self,
        provider: &str,
    ) -> Result<T, KeyProviderError> {
        serde_json::from_value(serde_json::Value::Object(self.values.clone())).map_err(|error| {
            KeyProviderError::InvalidSettings {
                provider: provider.to_string(),
                reason: without_values(&error.to_string()),
            }
        })
    }

    /// `path` as named in the settings: a relative one is next to the key
    /// provider file, wherever the process was started.
    pub fn resolve_path(&self, path: &Path) -> PathBuf {
        self.directory.join(path)
    }
}

/// Names only: somebody can have put a credential in the file.
impl fmt::Debug for KeyProviderSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyProviderSettings")
            .field("names", &self.values.keys().collect::<Vec<_>>())
            .field("directory", &self.directory)
            .finish()
    }
}

/// serde repeats a rejected value between double quotes, and names of fields
/// between backticks. Only the names may be shown.
fn without_values(message: &str) -> String {
    match (message.find('"'), message.rfind('"')) {
        (Some(first), Some(last)) if first < last => {
            format!("{}\"***\"{}", &message[..first], &message[last + 1..])
        }
        _ => message.to_string(),
    }
}

/// Builds a provider for an installation whose key provider file names it.
#[async_trait]
pub trait KeyProviderFactory: Send + Sync {
    /// What the file calls it: lowercase letters, digits and `-`, 32 at most,
    /// starting with a letter.
    fn name(&self) -> &str;

    /// Build it from the file's settings. Runs on the runtime that later calls
    /// it, before the database is opened. The [`KeyRef`] of the result starts
    /// with [`Self::name`].
    ///
    /// Leave talking to the service to [`KeyProvider`]: without a provider there
    /// is nothing an administrator could start the server with.
    async fn build(
        &self,
        settings: &KeyProviderSettings,
    ) -> Result<Arc<dyn KeyProvider>, KeyProviderError>;
}

/// Why a provider was not added. A mistake in the program, not in the
/// installation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyProviderRegistrationError {
    #[error(
        "'{name}' is not a name for a key provider: use lowercase letters, digits and '-', \
         {PROVIDER_NAME_MAX_LENGTH} at most, starting with a letter"
    )]
    InvalidName { name: String },

    #[error("a key provider named '{name}' is already registered")]
    AlreadyRegistered { name: String },
}

/// The providers a program knows besides [`LOCAL_KEY_PROVIDER`].
#[derive(Clone, Default)]
pub struct KeyProviderRegistry {
    factories: BTreeMap<String, Arc<dyn KeyProviderFactory>>,
}

impl KeyProviderRegistry {
    pub fn register(
        &mut self,
        factory: Arc<dyn KeyProviderFactory>,
    ) -> Result<(), KeyProviderRegistrationError> {
        let name = factory.name().to_string();
        let valid = name.len() <= PROVIDER_NAME_MAX_LENGTH
            && name.starts_with(|first: char| first.is_ascii_lowercase())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !valid {
            return Err(KeyProviderRegistrationError::InvalidName { name });
        }
        if name == LOCAL_KEY_PROVIDER || self.factories.contains_key(&name) {
            return Err(KeyProviderRegistrationError::AlreadyRegistered { name });
        }
        self.factories.insert(name, factory);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn KeyProviderFactory>> {
        self.factories.get(name).cloned()
    }

    /// Every name a key provider file can use, `local` first.
    pub fn names(&self) -> Vec<&str> {
        std::iter::once(LOCAL_KEY_PROVIDER)
            .chain(self.factories.keys().map(String::as_str))
            .collect()
    }
}

impl fmt::Debug for KeyProviderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("KeyProviderRegistry")
            .field(&self.names())
            .finish()
    }
}

/// Wraps data keys with the installation key.
pub struct LocalKeyProvider {
    installation_key: DataKey,
    key_ref: KeyRef,
}

impl LocalKeyProvider {
    pub(super) fn new(installation_key: DataKey, fingerprint: &str) -> Self {
        Self {
            installation_key,
            key_ref: KeyRef::new(LOCAL_KEY_PROVIDER, fingerprint),
        }
    }

    fn error(&self, operation: &'static str) -> impl Fn(EncryptionError) -> KeyProviderError + '_ {
        move |source| KeyProviderError::Local {
            key_ref: self.key_ref.clone(),
            operation,
            source,
        }
    }
}

impl fmt::Debug for LocalKeyProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalKeyProvider")
            .field("key_ref", &self.key_ref)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl KeyProvider for LocalKeyProvider {
    fn key_ref(&self) -> &KeyRef {
        &self.key_ref
    }

    async fn wrap(
        &self,
        key: &DataKey,
        binding: &KeyBinding,
    ) -> Result<WrappedKey, KeyProviderError> {
        seal_with(
            self.installation_key.expose(),
            key.expose(),
            &binding.associated_data(),
        )
        .map(WrappedKey)
        .map_err(self.error("seal"))
    }

    async fn unwrap(
        &self,
        wrapped: &WrappedKey,
        binding: &KeyBinding,
    ) -> Result<DataKey, KeyProviderError> {
        let opened = open_with(
            self.installation_key.expose(),
            wrapped.as_str(),
            &binding.associated_data(),
        )
        .map(Zeroizing::new)
        .map_err(self.error("open"))?;
        <[u8; 32]>::try_from(opened.as_slice())
            .map(DataKey::from_bytes)
            .map_err(|_| KeyProviderError::InvalidAnswer {
                provider: LOCAL_KEY_PROVIDER.to_string(),
                reason: format!("the opened key has {} bytes instead of 32", opened.len()),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::EncryptionService;
    use super::*;

    const KEY: &str = "12345678901234567890123456789012";
    const OTHER_KEY: &str = "abcdefghijklmnopqrstuvwxyz012345";

    fn local(key: &str) -> LocalKeyProvider {
        EncryptionService::new(key).unwrap().local_key_provider()
    }

    fn binding(installation: &str, id: &str, purpose: KeyPurpose) -> KeyBinding {
        KeyBinding::new(
            InstallationId::parse(installation).unwrap(),
            KeyId::parse(id).unwrap(),
            purpose,
        )
    }

    struct NamedFactory(&'static str);

    #[async_trait]
    impl KeyProviderFactory for NamedFactory {
        fn name(&self) -> &str {
            self.0
        }

        async fn build(
            &self,
            _: &KeyProviderSettings,
        ) -> Result<Arc<dyn KeyProvider>, KeyProviderError> {
            Ok(Arc::new(local(KEY)))
        }
    }

    #[tokio::test]
    async fn the_local_provider_opens_only_what_it_wrapped_for_that_binding() {
        let provider = local(KEY);
        let own = binding("one", "k1", KeyPurpose::Certificates);
        let key = DataKey::generate().unwrap();
        let wrapped = provider.wrap(&key, &own).await.unwrap();
        assert!(provider
            .unwrap(&wrapped, &own)
            .await
            .unwrap()
            .is_same_as(&key));

        for foreign in [
            binding("two", "k1", KeyPurpose::Certificates),
            binding("one", "k2", KeyPurpose::Certificates),
            binding("one", "k1", KeyPurpose::ProviderCredentials),
        ] {
            let error = provider.unwrap(&wrapped, &foreign).await.unwrap_err();
            assert!(!error.is_temporary(), "{foreign:?}: {error}");
        }

        let other = local(OTHER_KEY);
        assert_ne!(other.key_ref(), provider.key_ref());
        let error = other.unwrap(&wrapped, &own).await.unwrap_err().to_string();
        assert!(error.contains(other.key_ref().as_str()), "{error}");
    }

    /// Stored wrapped keys depend on these bytes: changing them makes every
    /// data key of every installation unreadable.
    #[test]
    fn the_associated_data_of_a_binding_is_pinned() {
        assert_eq!(
            binding("inst-1", "k1", KeyPurpose::ProviderCredentials).associated_data(),
            b"temps/data-key/v1/inst-1/provider_credentials/k1"
        );
    }

    #[test]
    fn an_installation_id_cannot_contain_the_separator() {
        for invalid in ["", "a/b", "UPPER", "with space", &"a".repeat(65)] {
            assert_eq!(InstallationId::parse(invalid), None, "{invalid}");
        }
        let uuid = "7d444840-9dc0-11d1-b245-5ffdce74fad2";
        assert_eq!(InstallationId::parse(uuid).unwrap().as_str(), uuid);
    }

    #[test]
    fn a_key_ref_names_its_provider() {
        let named = KeyRef::new("vault", "transit/temps:v2");
        assert_eq!(named.provider(), "vault");
        assert!(!named.is_local());
        assert!(local(KEY).key_ref().is_local());
    }

    #[test]
    fn only_an_unavailable_provider_is_tried_again() {
        let provider = || "p".to_string();
        let reason = || "r".to_string();
        assert!(KeyProviderError::Unavailable {
            provider: provider(),
            reason: reason()
        }
        .is_temporary());
        for permanent in [
            KeyProviderError::Refused {
                provider: provider(),
                reason: reason(),
            },
            KeyProviderError::InvalidAnswer {
                provider: provider(),
                reason: reason(),
            },
            KeyProviderError::InvalidSettings {
                provider: provider(),
                reason: reason(),
            },
            KeyProviderError::Local {
                key_ref: KeyRef::new("local", "00"),
                operation: "open",
                source: EncryptionError::Decrypt,
            },
        ] {
            assert!(!permanent.is_temporary(), "{permanent}");
        }
    }

    #[test]
    fn a_name_is_registered_once_and_local_is_taken() {
        let mut registry = KeyProviderRegistry::default();
        registry
            .register(Arc::new(NamedFactory("example")))
            .unwrap();
        for taken in ["example", LOCAL_KEY_PROVIDER] {
            assert_eq!(
                registry.register(Arc::new(NamedFactory(taken))),
                Err(KeyProviderRegistrationError::AlreadyRegistered {
                    name: taken.to_string()
                })
            );
        }
        for invalid in ["", "Vault", "a:b", "1st", "a b"] {
            assert!(matches!(
                registry.register(Arc::new(NamedFactory(invalid))),
                Err(KeyProviderRegistrationError::InvalidName { .. })
            ));
        }
        assert_eq!(registry.names(), ["local", "example"]);
        assert!(registry.get("example").is_some());
        assert!(registry.get("other").is_none());
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ExampleSettings {
        address: String,
        port: u16,
    }

    fn settings(value: serde_json::Value) -> KeyProviderSettings {
        KeyProviderSettings::new(
            value.as_object().expect("an object").clone(),
            "/srv/temps-data",
        )
    }

    #[test]
    fn settings_are_read_into_the_providers_own_type() {
        let settings = settings(serde_json::json!({ "address": "https://kms", "port": 1 }));
        let parsed: ExampleSettings = settings.parse("example").unwrap();
        assert_eq!((parsed.address.as_str(), parsed.port), ("https://kms", 1));
        assert_eq!(
            settings.resolve_path(Path::new("token")),
            Path::new("/srv/temps-data/token")
        );
        assert_eq!(
            settings.resolve_path(Path::new("/etc/token")),
            Path::new("/etc/token")
        );
    }

    #[test]
    fn wrong_settings_are_named_and_their_values_never_shown() {
        for (value, named) in [
            (
                serde_json::json!({ "address": "a", "port": "s3cret \"quoted\"" }),
                "u16",
            ),
            (
                serde_json::json!({ "address": "a", "port": 1, "token": "s3cret" }),
                "`token`",
            ),
            (serde_json::json!({ "address": "s3cret" }), "`port`"),
        ] {
            let settings = settings(value);
            assert!(!format!("{settings:?}").contains("s3cret"));
            let error = settings
                .parse::<ExampleSettings>("example")
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("example") && error.contains(named),
                "{error}"
            );
            assert!(!error.contains("s3cret"), "{error}");
        }
    }

    #[test]
    fn a_wrapped_key_is_not_printed() {
        assert!(!format!("{:?}", WrappedKey::new("wrapped-value")).contains("wrapped-value"));
    }
}
