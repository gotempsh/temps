// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Data keys: the keys below the installation key.
//!
//! The installation key seals every stored value directly today, and a value
//! does not say which key sealed it. To replace that key, a value has to name
//! its key. A value sealed with a data key does: `tk1:<key id>:<base64>`. The
//! original format is plain base64, which never contains `:`, so the two
//! cannot be confused, and a value without the prefix keeps being read with
//! the installation key.
//!
//! Data keys are stored in the database, sealed ("wrapped") by a
//! [`KeyProvider`]. One of them, the derivation key, seals nothing: names,
//! signatures and tokens Temps derives come from it, so they stay the same
//! when the installation key changes.

use super::{describe_base64_error, EncryptionError, EncryptionService, BASE64, NONCE_LENGTH};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use async_trait::async_trait;
use base64::Engine;
use std::collections::BTreeMap;
use std::fmt;
use zeroize::Zeroizing;

/// In front of every value sealed with a data key.
pub const DATA_KEY_PREFIX: &str = "tk1:";

const KEY_ID_BYTES: usize = 8;
const KEY_ID_MAX_LENGTH: usize = 32;

/// Names a data key in every value it seals. Never derived from the key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId(String);

impl KeyId {
    /// A fresh random id.
    pub fn generate() -> Result<Self, EncryptionError> {
        let mut bytes = [0u8; KEY_ID_BYTES];
        crate::ecies::fill_secure_random_bytes("generating a data key id", &mut bytes)?;
        Ok(Self(super::bytes_to_hex(&bytes)))
    }

    /// `value` as a key id: lowercase letters and digits, 32 at most.
    pub fn parse(value: &str) -> Option<Self> {
        let valid = !value.is_empty()
            && value.len() <= KEY_ID_MAX_LENGTH
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
        valid.then(|| Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a data key is for. A key is only ever used for one purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyPurpose {
    /// Names, signatures and tokens Temps derives; it seals no value.
    Derivation,
    /// Private keys of certificates and certificate authorities.
    Certificates,
    /// What the control plane uses to reach its nodes and their parts.
    NodeCredentials,
    /// Variables, secrets and payloads of the workloads.
    EnvironmentSecrets,
    /// Credentials of the services Temps talks to, and of its users.
    ProviderCredentials,
}

impl KeyPurpose {
    pub const ALL: [Self; 5] = [
        Self::Derivation,
        Self::Certificates,
        Self::NodeCredentials,
        Self::EnvironmentSecrets,
        Self::ProviderCredentials,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Derivation => "derivation",
            Self::Certificates => "certificates",
            Self::NodeCredentials => "node_credentials",
            Self::EnvironmentSecrets => "environment_secrets",
            Self::ProviderCredentials => "provider_credentials",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|purpose| purpose.as_str() == value)
    }
}

/// A 256-bit key that seals stored values, or derives others.
#[derive(Clone)]
pub struct DataKey(Zeroizing<[u8; 32]>);

impl DataKey {
    /// A fresh random key.
    pub fn generate() -> Result<Self, EncryptionError> {
        let mut key = Zeroizing::new([0u8; 32]);
        crate::ecies::fill_secure_random_bytes("generating a data key", key.as_mut())?;
        Ok(Self(key))
    }

    pub(super) fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub(super) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for DataKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataKey(***)")
    }
}

/// The data keys a process has opened.
#[derive(Debug, Clone, Default)]
pub struct KeyRing {
    sealing: BTreeMap<KeyId, DataKey>,
    derivation: Option<DataKey>,
}

impl KeyRing {
    /// Add an opened key. The derivation key takes its own place, so a value
    /// that names it does not open.
    pub fn insert(&mut self, id: KeyId, purpose: KeyPurpose, key: DataKey) {
        if purpose == KeyPurpose::Derivation {
            self.derivation = Some(key);
        } else {
            self.sealing.insert(id, key);
        }
    }

    pub(super) fn sealing(&self, id: &KeyId) -> Option<&DataKey> {
        self.sealing.get(id)
    }

    pub(super) fn derivation(&self) -> Option<&DataKey> {
        self.derivation.as_ref()
    }

    /// Ids of the keys that seal values, in order.
    pub fn sealing_ids(&self) -> impl Iterator<Item = &KeyId> {
        self.sealing.keys()
    }
}

/// Names the key a provider wraps with, not its content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyRef(String);

impl KeyRef {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KeyRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A data key sealed by a provider, as stored.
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

/// Why a provider could not wrap or unwrap a data key. No variant carries key
/// material.
#[derive(Debug, thiserror::Error)]
pub enum KeyProviderError {
    #[error("data key {key_id} ({}) could not be {operation} with key {key_ref}: {source}", purpose.as_str())]
    Local {
        key_id: KeyId,
        purpose: KeyPurpose,
        key_ref: KeyRef,
        operation: &'static str,
        source: EncryptionError,
    },

    #[error("data key {key_id} ({}), opened with key {key_ref}, is {length} bytes instead of 32", purpose.as_str())]
    KeyLength {
        key_id: KeyId,
        purpose: KeyPurpose,
        key_ref: KeyRef,
        length: usize,
    },

    #[error("the key provider holding {key_ref} is unavailable: {reason}")]
    Unavailable { key_ref: KeyRef, reason: String },
}

/// Holds the key that protects the data keys. Called when a process starts and
/// when a new data key appears, never to serve a request.
#[async_trait]
pub trait KeyProvider: Send + Sync {
    /// The key this provider wraps with, stored next to what it wrapped.
    fn key_ref(&self) -> &KeyRef;

    async fn wrap(
        &self,
        id: &KeyId,
        purpose: KeyPurpose,
        key: &DataKey,
    ) -> Result<WrappedKey, KeyProviderError>;

    async fn unwrap(
        &self,
        id: &KeyId,
        purpose: KeyPurpose,
        wrapped: &WrappedKey,
    ) -> Result<DataKey, KeyProviderError>;
}

/// Wraps data keys with the installation key: the file in the data directory,
/// or the injected value.
pub struct LocalKeyProvider {
    installation_key: DataKey,
    key_ref: KeyRef,
}

impl fmt::Debug for LocalKeyProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalKeyProvider")
            .field("key_ref", &self.key_ref)
            .finish()
    }
}

fn wrapping_scope(id: &KeyId, purpose: KeyPurpose) -> Vec<u8> {
    format!("temps/data-key/v1/{}/{id}", purpose.as_str()).into_bytes()
}

#[async_trait]
impl KeyProvider for LocalKeyProvider {
    fn key_ref(&self) -> &KeyRef {
        &self.key_ref
    }

    async fn wrap(
        &self,
        id: &KeyId,
        purpose: KeyPurpose,
        key: &DataKey,
    ) -> Result<WrappedKey, KeyProviderError> {
        seal_with(
            self.installation_key.bytes(),
            key.bytes(),
            &wrapping_scope(id, purpose),
        )
        .map(WrappedKey)
        .map_err(|source| KeyProviderError::Local {
            key_id: id.clone(),
            purpose,
            key_ref: self.key_ref.clone(),
            operation: "sealed",
            source,
        })
    }

    async fn unwrap(
        &self,
        id: &KeyId,
        purpose: KeyPurpose,
        wrapped: &WrappedKey,
    ) -> Result<DataKey, KeyProviderError> {
        let opened = open_with(
            self.installation_key.bytes(),
            wrapped.as_str(),
            &wrapping_scope(id, purpose),
        )
        .map(Zeroizing::new)
        .map_err(|source| KeyProviderError::Local {
            key_id: id.clone(),
            purpose,
            key_ref: self.key_ref.clone(),
            operation: "opened",
            source,
        })?;
        let bytes =
            <[u8; 32]>::try_from(opened.as_slice()).map_err(|_| KeyProviderError::KeyLength {
                key_id: id.clone(),
                purpose,
                key_ref: self.key_ref.clone(),
                length: opened.len(),
            })?;
        Ok(DataKey::from_bytes(bytes))
    }
}

/// AES-256-GCM encrypt `data` under `key`, binding it to `associated_data`;
/// returns base64 of `nonce || ciphertext+tag`.
pub(super) fn seal_with(
    key: &[u8; 32],
    data: &[u8],
    associated_data: &[u8],
) -> Result<String, EncryptionError> {
    Ok(BASE64.encode(seal_bytes(key, data, associated_data)?))
}

/// [`seal_with`] before base64.
pub(super) fn seal_bytes(
    key: &[u8; 32],
    data: &[u8],
    associated_data: &[u8],
) -> Result<Vec<u8>, EncryptionError> {
    let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key));
    let mut nonce = [0u8; NONCE_LENGTH];
    crate::ecies::fill_secure_random_bytes("generating an encryption nonce", &mut nonce)?;
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: data,
                aad: associated_data,
            },
        )
        .map_err(|_| EncryptionError::Encrypt)?;
    let mut combined = nonce.to_vec();
    combined.extend(ciphertext);
    Ok(combined)
}

/// Inverse of [`seal_with`].
pub(super) fn open_with(
    key: &[u8; 32],
    encoded: &str,
    associated_data: &[u8],
) -> Result<Vec<u8>, EncryptionError> {
    let data = BASE64
        .decode(encoded)
        .map_err(|error| EncryptionError::InvalidBase64 {
            reason: describe_base64_error(&error),
        })?;
    if data.len() < NONCE_LENGTH {
        return Err(EncryptionError::Truncated { length: data.len() });
    }
    let (nonce, ciphertext) = data.split_at(NONCE_LENGTH);
    let nonce = Nonce::try_from(nonce).map_err(|error| EncryptionError::InvalidNonce {
        reason: error.to_string(),
    })?;
    Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key))
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad: associated_data,
            },
        )
        .map_err(|_| EncryptionError::Decrypt)
}

/// A stored value's data key and body, or `None` for the original format.
pub(super) fn split_named(value: &str) -> Result<Option<(KeyId, &str)>, EncryptionError> {
    let Some(rest) = value.strip_prefix(DATA_KEY_PREFIX) else {
        return Ok(None);
    };
    rest.split_once(':')
        .and_then(|(id, body)| Some((KeyId::parse(id)?, body)))
        .map(Some)
        .ok_or(EncryptionError::MalformedKeyId)
}

impl EncryptionService {
    /// The data key that sealed `value`, or `None` when the installation key
    /// did.
    pub fn data_key_of(value: &str) -> Result<Option<KeyId>, EncryptionError> {
        Ok(split_named(value)?.map(|(id, _)| id))
    }

    /// Replace the data keys this process has opened. Readers see the old set
    /// or the new one, never a mix.
    pub fn install_data_keys(&self, ring: KeyRing) {
        self.ring.store(std::sync::Arc::new(ring));
    }

    /// The data keys this process has opened.
    pub fn data_keys(&self) -> std::sync::Arc<KeyRing> {
        self.ring.load_full()
    }

    /// Encrypt `data` with the data key `id`. The value names the key.
    pub fn encrypt_with_data_key(
        &self,
        id: &KeyId,
        data: &[u8],
    ) -> Result<String, EncryptionError> {
        self.encrypt_with_data_key_and_aad(id, data, &[])
    }

    /// [`Self::encrypt_with_data_key`], bound to `associated_data` as
    /// [`Self::encrypt_with_aad`] binds it.
    pub fn encrypt_with_data_key_and_aad(
        &self,
        id: &KeyId,
        data: &[u8],
        associated_data: &[u8],
    ) -> Result<String, EncryptionError> {
        let ring = self.ring.load();
        let key = ring
            .sealing(id)
            .ok_or_else(|| EncryptionError::UnknownDataKey { key_id: id.clone() })?;
        let body = seal_with(key.bytes(), data, associated_data)?;
        Ok(format!("{DATA_KEY_PREFIX}{id}:{body}"))
    }

    /// Wraps data keys with this service's installation key.
    pub fn local_key_provider(&self) -> LocalKeyProvider {
        let reference = self.derive_from_installation_key("temps/installation-key-ref/v1");
        LocalKeyProvider {
            installation_key: DataKey::from_bytes(*self.master_key),
            key_ref: KeyRef::new(format!("local:{}", super::bytes_to_hex(&reference[..8]))),
        }
    }

    /// The installation key as the first derivation key, so what was derived
    /// from it so far stays the same.
    pub fn original_derivation_key(&self) -> DataKey {
        DataKey::from_bytes(*self.master_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "12345678901234567890123456789012";
    const OTHER_KEY: &str = "abcdefghijklmnopqrstuvwxyz012345";

    fn service_with(id: &str) -> (EncryptionService, KeyId) {
        let service = EncryptionService::new(KEY).unwrap();
        let id = KeyId::parse(id).unwrap();
        let mut ring = KeyRing::default();
        ring.insert(
            id.clone(),
            KeyPurpose::EnvironmentSecrets,
            DataKey::generate().unwrap(),
        );
        service.install_data_keys(ring);
        (service, id)
    }

    #[test]
    fn a_value_names_the_data_key_that_sealed_it() {
        let (service, id) = service_with("k1");
        let sealed = service.encrypt_with_data_key(&id, b"secret").unwrap();
        assert!(sealed.starts_with("tk1:k1:"), "{sealed}");
        assert_eq!(service.decrypt(&sealed).unwrap(), b"secret");
        assert_eq!(service.decrypt_string(&sealed).unwrap(), "secret");
        assert_eq!(EncryptionService::data_key_of(&sealed).unwrap(), Some(id));
    }

    #[test]
    fn a_value_from_before_data_keys_still_opens_and_new_values_keep_that_format() {
        let before = EncryptionService::new(KEY)
            .unwrap()
            .encrypt_string("written by the previous release")
            .unwrap();
        let (service, _) = service_with("k1");
        assert_eq!(
            service.decrypt_string(&before).unwrap(),
            "written by the previous release"
        );
        let now = service.encrypt_string("x").unwrap();
        assert!(!now.contains(':'));
        assert_eq!(EncryptionService::data_key_of(&now).unwrap(), None);
        // A release that knows no data keys reads it.
        assert_eq!(
            EncryptionService::new(KEY)
                .unwrap()
                .decrypt_string(&now)
                .unwrap(),
            "x"
        );
    }

    #[test]
    fn associated_data_binds_a_value_sealed_with_a_data_key() {
        let (service, id) = service_with("k1");
        let sealed = service
            .encrypt_with_data_key_and_aad(&id, b"payload", b"run:1")
            .unwrap();
        assert_eq!(
            service.decrypt_with_aad(&sealed, b"run:1").unwrap(),
            b"payload"
        );
        assert!(matches!(
            service.decrypt_with_aad(&sealed, b"run:2"),
            Err(EncryptionError::Decrypt)
        ));
        assert!(matches!(
            service.decrypt(&sealed),
            Err(EncryptionError::Decrypt)
        ));
    }

    #[test]
    fn a_key_this_process_has_not_opened_is_named_in_the_error() {
        let (writer, id) = service_with("k2");
        let sealed = writer.encrypt_with_data_key(&id, b"secret").unwrap();
        let reader = EncryptionService::new(KEY).unwrap();
        let error = reader.decrypt(&sealed).unwrap_err();
        assert!(matches!(&error, EncryptionError::UnknownDataKey { key_id } if *key_id == id));
        assert!(error.to_string().contains("k2"));
        assert!(matches!(
            reader.encrypt_with_data_key(&id, b"x"),
            Err(EncryptionError::UnknownDataKey { .. })
        ));
    }

    #[test]
    fn a_value_moved_under_another_key_id_does_not_open() {
        let service = EncryptionService::new(KEY).unwrap();
        let mut ring = KeyRing::default();
        let (one, two) = (KeyId::parse("one").unwrap(), KeyId::parse("two").unwrap());
        for (id, purpose) in [
            (&one, KeyPurpose::Certificates),
            (&two, KeyPurpose::ProviderCredentials),
        ] {
            ring.insert(id.clone(), purpose, DataKey::generate().unwrap());
        }
        service.install_data_keys(ring);
        let sealed = service.encrypt_with_data_key(&one, b"secret").unwrap();
        let moved = sealed.replacen("tk1:one:", "tk1:two:", 1);
        assert!(matches!(
            service.decrypt(&moved),
            Err(EncryptionError::Decrypt)
        ));
    }

    #[test]
    fn a_damaged_key_id_is_refused_without_repeating_the_value() {
        let (service, _) = service_with("k1");
        for value in ["tk1:", "tk1:k1", "tk1::AAAA", "tk1:NOT-AN-ID:AAAA"] {
            let error = service.decrypt(value).unwrap_err();
            assert!(matches!(error, EncryptionError::MalformedKeyId), "{value}");
            assert!(!error.to_string().contains("NOT-AN-ID"));
        }
    }

    #[test]
    fn derived_values_follow_the_derivation_key_and_not_the_installation_key() {
        let original = EncryptionService::new(KEY).unwrap();
        let before = original.derive_subkey("temps:dns-ownership:v1");

        let replaced = EncryptionService::new(OTHER_KEY).unwrap();
        assert_ne!(replaced.derive_subkey("temps:dns-ownership:v1"), before);
        let mut ring = KeyRing::default();
        ring.insert(
            KeyId::generate().unwrap(),
            KeyPurpose::Derivation,
            original.original_derivation_key(),
        );
        replaced.install_data_keys(ring);
        assert_eq!(replaced.derive_subkey("temps:dns-ownership:v1"), before);
    }

    #[test]
    fn the_derivation_key_opens_no_value() {
        let service = EncryptionService::new(KEY).unwrap();
        let id = KeyId::parse("d1").unwrap();
        let mut ring = KeyRing::default();
        ring.insert(
            id.clone(),
            KeyPurpose::Derivation,
            service.original_derivation_key(),
        );
        service.install_data_keys(ring);
        assert!(matches!(
            service.encrypt_with_data_key(&id, b"x"),
            Err(EncryptionError::UnknownDataKey { .. })
        ));
    }

    #[tokio::test]
    async fn the_local_provider_opens_only_what_it_wrapped_for_that_id_and_purpose() {
        let service = EncryptionService::new(KEY).unwrap();
        let provider = service.local_key_provider();
        let id = KeyId::generate().unwrap();
        let key = DataKey::generate().unwrap();
        let wrapped = provider
            .wrap(&id, KeyPurpose::Certificates, &key)
            .await
            .unwrap();
        let opened = provider
            .unwrap(&id, KeyPurpose::Certificates, &wrapped)
            .await
            .unwrap();
        assert_eq!(opened.bytes(), key.bytes());

        assert!(provider
            .unwrap(&id, KeyPurpose::ProviderCredentials, &wrapped)
            .await
            .is_err());
        assert!(provider
            .unwrap(
                &KeyId::generate().unwrap(),
                KeyPurpose::Certificates,
                &wrapped
            )
            .await
            .is_err());
        let other = EncryptionService::new(OTHER_KEY)
            .unwrap()
            .local_key_provider();
        assert_ne!(other.key_ref(), provider.key_ref());
        let error = other
            .unwrap(&id, KeyPurpose::Certificates, &wrapped)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(id.as_str()), "{error}");
    }

    #[test]
    fn nothing_prints_a_key() {
        let service = EncryptionService::new(KEY).unwrap();
        let mut ring = KeyRing::default();
        ring.insert(
            KeyId::parse("k1").unwrap(),
            KeyPurpose::Certificates,
            service.original_derivation_key(),
        );
        for printed in [
            format!("{ring:?}"),
            format!("{:?}", service.local_key_provider()),
            format!("{:?}", service.original_derivation_key()),
            format!("{:?}", WrappedKey::new("wrapped-value")),
        ] {
            assert!(!printed.contains(KEY) && !printed.contains("wrapped-value"));
            assert!(!printed.contains("49, 50"), "{printed}");
        }
    }

    #[test]
    fn a_purpose_is_stored_and_read_by_name() {
        for purpose in KeyPurpose::ALL {
            assert_eq!(KeyPurpose::parse(purpose.as_str()), Some(purpose));
        }
        assert_eq!(KeyPurpose::parse("anything else"), None);
    }
}
