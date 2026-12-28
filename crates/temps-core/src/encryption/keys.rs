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
//! A value sealed for a registered column ([`super::stored`]) also names that
//! column, `tk1:<key id>:<table>.<column>:<base64>`, and the name is
//! authenticated: put into another column, it does not open there
//! ([`EncryptionService::decrypt_in`]).
//!
//! Data keys are stored in the database, sealed ("wrapped") by a
//! [`KeyProvider`](super::provider::KeyProvider). One of them, the derivation key, seals nothing: names,
//! signatures and tokens Temps derives come from it, so they stay the same
//! when the installation key changes.

use super::{describe_base64_error, EncryptionError, EncryptionService, BASE64, NONCE_LENGTH};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use std::collections::BTreeMap;
use std::fmt;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// In front of every value sealed with a data key.
pub const DATA_KEY_PREFIX: &str = "tk1:";

const KEY_ID_BYTES: usize = 8;
const KEY_ID_MAX_LENGTH: usize = 32;
const CHECK_VALUE_BYTES: usize = 16;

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
    /// A purpose added here has no key on an installation that already seals with
    /// data keys: whoever adds one creates it there too.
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

    /// The key a provider unwrapped. Copies of `bytes` the caller keeps are the
    /// caller's to erase.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// The key itself, for a provider to wrap. Never log it, store it or put it
    /// in an error.
    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }

    /// Whether both are the same key, in constant time.
    pub fn is_same_as(&self, other: &Self) -> bool {
        self.0.as_slice().ct_eq(other.0.as_slice()).into()
    }

    /// A value stored beside the wrapped key that recognizes this key and tells
    /// nothing about it: an HMAC under a random 256-bit key. An unwrapped key
    /// is compared with it before it is used, so a provider that answers with
    /// another key is caught before anything is sealed with that key.
    pub fn check_value(&self, id: &KeyId) -> String {
        let check = super::derive(&self.0, &format!("temps/data-key-check/v1/{id}"));
        super::bytes_to_hex(&check[..CHECK_VALUE_BYTES])
    }

    /// Whether `stored` is this key's [`Self::check_value`].
    pub fn matches_check_value(&self, id: &KeyId, stored: &str) -> bool {
        self.check_value(id)
            .as_bytes()
            .ct_eq(stored.as_bytes())
            .into()
    }
}

impl fmt::Debug for DataKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataKey(***)")
    }
}

/// Whether the data keys a process seals with can still be opened from its
/// database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StoredDataKeys {
    Complete = 0,
    /// They are not there, and the database does without: it was restored to an
    /// earlier time, or replaced. A restart goes on with what it has.
    Gone = 1,
    /// A key or its wrapped form was deleted or changed, and no start would open
    /// it. The running processes are the last to have it.
    Damaged = 2,
}

/// The data keys a process has opened.
#[derive(Debug, Clone, Default)]
pub struct KeyRing {
    sealing: BTreeMap<KeyId, (KeyPurpose, DataKey)>,
    derivation: Option<(KeyId, DataKey)>,
    /// The key new values are sealed with, by purpose.
    active: BTreeMap<KeyPurpose, KeyId>,
    /// The installation key seals nothing new any more.
    only_data_keys: bool,
}

impl KeyRing {
    /// Add an opened key. The derivation key takes its own place, so a value
    /// that names it does not open.
    pub fn insert(&mut self, id: KeyId, purpose: KeyPurpose, key: DataKey) {
        if purpose == KeyPurpose::Derivation {
            self.derivation = Some((id, key));
        } else {
            self.sealing.insert(id, (purpose, key));
        }
    }

    /// Seal new values for `purpose` with the key `id` from now on. It need not
    /// be open: sealing then fails, because falling back to the installation
    /// key would undo the protection without anyone noticing.
    pub fn activate(&mut self, purpose: KeyPurpose, id: KeyId) {
        if purpose != KeyPurpose::Derivation {
            self.active.insert(purpose, id);
        }
    }

    /// From now on a purpose without an active key seals nothing, instead of
    /// going back to the installation key.
    pub fn require_data_keys(&mut self) {
        self.only_data_keys = true;
    }

    pub fn requires_data_keys(&self) -> bool {
        self.only_data_keys
    }

    /// The key that seals new values for `purpose`; `None` while the
    /// installation key does.
    pub fn active(&self, purpose: KeyPurpose) -> Option<&KeyId> {
        self.active.get(&purpose)
    }

    /// The keys that seal new values, once each.
    pub fn active_ids(&self) -> impl Iterator<Item = &KeyId> {
        self.active
            .values()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
    }

    /// The open keys a start needs once data keys seal: those of
    /// [`Self::active_ids`], and the derivation key. None before that.
    pub fn in_use(&self) -> Vec<KeyId> {
        let mut ids: Vec<KeyId> = self
            .active_ids()
            .filter(|id| self.sealing.contains_key(*id))
            .cloned()
            .collect();
        if !ids.is_empty() {
            ids.extend(self.derivation.as_ref().map(|(id, _)| id.clone()));
        }
        ids
    }

    /// Whether the open key `id` is the one `check_value` was stored for.
    pub fn matches_check_value(&self, id: &KeyId, check_value: &str) -> bool {
        self.sealing(id)
            .or_else(|| {
                let (derivation, key) = self.derivation.as_ref()?;
                (derivation == id).then_some(key)
            })
            .is_some_and(|key| key.matches_check_value(id, check_value))
    }

    /// Whether this process has every key that seals new values. Without one of
    /// them, values that do not open here say nothing about the values.
    pub fn seals_every_purpose(&self) -> bool {
        KeyPurpose::ALL
            .into_iter()
            .filter(|purpose| *purpose != KeyPurpose::Derivation)
            .all(|purpose| {
                self.active(purpose)
                    .is_some_and(|id| self.sealing(id).is_some())
            })
    }

    pub(super) fn sealing(&self, id: &KeyId) -> Option<&DataKey> {
        self.sealing.get(id).map(|(_, key)| key)
    }

    /// What the open key `id` seals.
    pub fn purpose_of(&self, id: &KeyId) -> Option<KeyPurpose> {
        self.sealing.get(id).map(|(purpose, _)| *purpose)
    }

    pub(super) fn derivation(&self) -> Option<&DataKey> {
        self.derivation.as_ref().map(|(_, key)| key)
    }

    /// Whether the key `id` is open, whatever it is for.
    pub fn contains(&self, id: &KeyId) -> bool {
        self.sealing.contains_key(id)
            || self
                .derivation
                .as_ref()
                .is_some_and(|(derivation, _)| derivation == id)
    }

    /// Ids of the keys that seal values, in order.
    pub fn sealing_ids(&self) -> impl Iterator<Item = &KeyId> {
        self.sealing.keys()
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

/// A value sealed with a data key, taken apart.
pub(super) struct Named<'a> {
    pub(super) key_id: KeyId,
    /// The column it was sealed for.
    pub(super) place: Option<&'a str>,
    pub(super) body: &'a str,
}

/// The parts of a value sealed with a data key, or `None` for the original
/// format.
pub(super) fn split_named(value: &str) -> Result<Option<Named<'_>>, EncryptionError> {
    let Some(rest) = value.strip_prefix(DATA_KEY_PREFIX) else {
        return Ok(None);
    };
    let (id, rest) = rest
        .split_once(':')
        .ok_or(EncryptionError::MalformedKeyId)?;
    let key_id = KeyId::parse(id).ok_or(EncryptionError::MalformedKeyId)?;
    // Base64 has no `:`.
    let (place, body) = match rest.split_once(':') {
        Some((place, body)) => (Some(place), body),
        None => (None, rest),
    };
    Ok(Some(Named {
        key_id,
        place,
        body,
    }))
}

/// The shortest value: a nonce and a tag, in base64 without its padding.
const SHORTEST_BODY: usize = (NONCE_LENGTH + 16) * 4 / 3 + 1;

/// The value sealed with a data key that `text` starts with. A text that only
/// looks like the beginning of one is none: anybody can write `tk1:` and the id
/// of a key.
pub fn sealed_at_start(text: &str) -> Option<&str> {
    let length_of = |text: &str, belongs: fn(u8) -> bool| {
        text.bytes()
            .position(|byte| !belongs(byte))
            .unwrap_or(text.len())
    };
    let is_name = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
    let rest = text.strip_prefix(DATA_KEY_PREFIX)?;
    let (id, rest) = rest.split_once(':')?;
    KeyId::parse(id)?;
    let place_length = length_of(rest, |byte| {
        byte.is_ascii_graphic() && !matches!(byte, b':' | b'"' | b'\'' | b'\\')
    });
    let body = match rest.get(place_length..)?.strip_prefix(':') {
        Some(body) => {
            let (table, column) = rest.get(..place_length)?.split_once('.')?;
            let column = column.split_once('/').map_or(column, |(column, _)| column);
            let named = |name: &str| !name.is_empty() && name.bytes().all(is_name);
            if !named(table) || !named(column) {
                return None;
            }
            body
        }
        None => rest,
    };
    let length = length_of(body, |byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')
    });
    if length < SHORTEST_BODY {
        return None;
    }
    let padding = body
        .bytes()
        .skip(length)
        .take(2)
        .take_while(|byte| *byte == b'=')
        .count();
    let before = text.len() - body.len();
    text.get(..before + length + padding)
}

/// What a value is authenticated with: the column it is for, and what its owner
/// binds it to.
fn authenticated(place: Option<&str>, associated_data: &[u8]) -> Vec<u8> {
    let Some(place) = place else {
        return associated_data.to_vec();
    };
    // No other associated data starts like this, and the length keeps the two
    // parts apart.
    let mut all = format!("temps/stored-in/v1/{}/{place}/", place.len()).into_bytes();
    all.extend_from_slice(associated_data);
    all
}

impl EncryptionService {
    /// The data key that sealed `value`, or `None` when the installation key
    /// did.
    pub fn data_key_of(value: &str) -> Result<Option<KeyId>, EncryptionError> {
        Ok(split_named(value)?.map(|named| named.key_id))
    }

    /// Whether all of `value` has the form of one a data key sealed. An ordinary
    /// text can start like one.
    pub fn is_sealed_with_data_key(value: &str) -> bool {
        sealed_at_start(value) == Some(value)
            && split_named(value)
                .ok()
                .flatten()
                .is_some_and(|named| BASE64.decode(named.body).is_ok())
    }

    /// Whether `value` is one that a data key of this installation sealed: it has
    /// the form of one, and names a key that is open here. The form alone says
    /// little, because people store texts of their own in it.
    pub fn is_sealed_here(&self, value: &str) -> bool {
        Self::is_sealed_with_data_key(value)
            && Self::data_key_of(value)
                .is_ok_and(|id| id.is_some_and(|id| self.ring.load().contains(&id)))
    }

    /// The column `value` says it was sealed for. Only opening it shows that this
    /// is true.
    pub fn place_of(value: &str) -> Result<Option<&str>, EncryptionError> {
        Ok(split_named(value)?.and_then(|named| named.place))
    }

    /// Seal a value for the registered column `place` names, as
    /// `<table>.<column>`, with `/<path>` for a field in a JSON document
    /// ([`super::stored::EncryptedColumn::place`]). The registry says which data
    /// key. The value names the column and opens in no other.
    ///
    /// Until this installation uses data keys, it is sealed as before.
    ///
    /// For a value somebody entered: refused while the key does not fit
    /// ([`super::saves`]). For what Temps makes itself, use
    /// [`EncryptionService::made_by_temps`].
    pub fn encrypt_in(&self, place: &str, data: &[u8]) -> Result<String, EncryptionError> {
        self.refuse_entered()?;
        self.seal_in(place, data)
    }

    pub(super) fn seal_in(&self, place: &str, data: &[u8]) -> Result<String, EncryptionError> {
        let purpose =
            super::stored::purpose_of(place).ok_or_else(|| EncryptionError::UnknownPlace {
                place: place.to_string(),
            })?;
        self.seal(purpose, Some(place), data, &[])
    }

    /// [`Self::encrypt_in`] for a string.
    pub fn encrypt_string_in(&self, place: &str, data: &str) -> Result<String, EncryptionError> {
        self.encrypt_in(place, data.as_bytes())
    }

    /// Open a value read from the column `place` names. One sealed for another
    /// column is refused, and one sealed with a key for something else. One that
    /// names no column still opens when its key is the column's or the one
    /// [`EncryptionService::encrypt`] uses: it is from before data keys, or its
    /// writer did not say.
    pub fn decrypt_in(&self, place: &str, value: &str) -> Result<Vec<u8>, EncryptionError> {
        let purpose =
            super::stored::purpose_of(place).ok_or_else(|| EncryptionError::UnknownPlace {
                place: place.to_string(),
            })?;
        let Some(named) = split_named(value)? else {
            return self.decrypt(value);
        };
        if let Some(sealed_for) = named.place {
            if sealed_for != place {
                return Err(EncryptionError::WrongPlace {
                    sealed_for: sealed_for.to_string(),
                    read_from: place.to_string(),
                });
            }
        }
        let is_for_this = |sealed_with| {
            sealed_with == purpose
                || (named.place.is_none() && sealed_with == KeyPurpose::ProviderCredentials)
        };
        match self.ring.load().purpose_of(&named.key_id) {
            Some(sealed_with) if !is_for_this(sealed_with) => Err(EncryptionError::WrongPurpose {
                place: place.to_string(),
                key_id: named.key_id,
            }),
            Some(_) | None => self.open_named(&named, &[]),
        }
    }

    fn seal(
        &self,
        purpose: KeyPurpose,
        place: Option<&str>,
        data: &[u8],
        associated_data: &[u8],
    ) -> Result<String, EncryptionError> {
        self.refuse_any()?;
        self.refuse_without_stored_keys()?;
        // One ring for the choice and the key.
        let ring = self.ring.load();
        let Some(id) = ring.active(purpose) else {
            if ring.requires_data_keys() {
                return Err(EncryptionError::NoActiveDataKey {
                    purpose: purpose.as_str(),
                });
            }
            return seal_with(&self.master_key, data, associated_data);
        };
        let key = ring
            .sealing(id)
            .ok_or_else(|| EncryptionError::UnknownDataKey { key_id: id.clone() })?;
        let body = seal_with(key.expose(), data, &authenticated(place, associated_data))?;
        Ok(match place {
            Some(place) => format!("{DATA_KEY_PREFIX}{id}:{place}:{body}"),
            None => format!("{DATA_KEY_PREFIX}{id}:{body}"),
        })
    }

    /// Open a value sealed with a data key.
    pub(super) fn open_named(
        &self,
        named: &Named<'_>,
        associated_data: &[u8],
    ) -> Result<Vec<u8>, EncryptionError> {
        let ring = self.ring.load();
        let Some(key) = ring.sealing(&named.key_id) else {
            // Another process may just have added it.
            self.key_missing.notify_one();
            return Err(EncryptionError::UnknownDataKey {
                key_id: named.key_id.clone(),
            });
        };
        let authenticated = authenticated(named.place, associated_data);
        open_with(key.expose(), named.body, &authenticated)
    }

    /// Resolves once a value named a data key this process has not opened.
    pub async fn data_key_missing(&self) {
        self.key_missing.notified().await;
    }

    /// Say whether the data keys that seal new values can still be opened from the
    /// database. While they cannot, nothing is sealed, with the installation key
    /// neither: what this process would seal could not be read after a restart.
    /// What is open here still opens.
    ///
    /// Returns whether that is new.
    pub fn set_stored_data_keys(&self, stored: StoredDataKeys) -> bool {
        self.stored_keys
            .swap(stored as u8, std::sync::atomic::Ordering::AcqRel)
            != stored as u8
    }

    /// What was last said about the data keys in the database.
    pub fn stored_data_keys(&self) -> StoredDataKeys {
        let stored = self.stored_keys.load(std::sync::atomic::Ordering::Acquire);
        [StoredDataKeys::Gone, StoredDataKeys::Damaged]
            .into_iter()
            .find(|state| *state as u8 == stored)
            .unwrap_or(StoredDataKeys::Complete)
    }

    fn refuse_without_stored_keys(&self) -> Result<(), EncryptionError> {
        match self.stored_data_keys() {
            StoredDataKeys::Complete => Ok(()),
            StoredDataKeys::Gone => Err(EncryptionError::DataKeysGone),
            StoredDataKeys::Damaged => Err(EncryptionError::DataKeysDamaged),
        }
    }

    /// Seal with the installation key, in the format from before data keys. For
    /// values this process sealed with data keys that are gone from a database
    /// that never had them, and for nothing else.
    pub fn encrypt_with_installation_key(
        &self,
        data: &[u8],
        associated_data: &[u8],
    ) -> Result<String, EncryptionError> {
        self.refuse_any()?;
        seal_with(&self.master_key, data, associated_data)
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

    /// Encrypt a stored value of `purpose`: with its data key once this
    /// installation uses data keys, with the installation key until then.
    pub fn encrypt_for(&self, purpose: KeyPurpose, data: &[u8]) -> Result<String, EncryptionError> {
        self.refuse_entered()?;
        self.encrypt_for_with_aad(purpose, data, &[])
    }

    /// [`Self::encrypt_for`] for a string.
    pub fn encrypt_string_for(
        &self,
        purpose: KeyPurpose,
        data: &str,
    ) -> Result<String, EncryptionError> {
        self.encrypt_for(purpose, data.as_bytes())
    }

    /// [`Self::encrypt_for`], bound to `associated_data` as
    /// [`Self::encrypt_with_aad`] binds it.
    pub fn encrypt_for_with_aad(
        &self,
        purpose: KeyPurpose,
        data: &[u8],
        associated_data: &[u8],
    ) -> Result<String, EncryptionError> {
        self.seal(purpose, None, data, associated_data)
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
        self.refuse_any()?;
        self.refuse_without_stored_keys()?;
        let ring = self.ring.load();
        let key = ring
            .sealing(id)
            .ok_or_else(|| EncryptionError::UnknownDataKey { key_id: id.clone() })?;
        let body = seal_with(key.expose(), data, associated_data)?;
        Ok(format!("{DATA_KEY_PREFIX}{id}:{body}"))
    }

    /// Wraps data keys with this service's installation key.
    pub fn local_key_provider(&self) -> super::provider::LocalKeyProvider {
        let reference = self.derive_from_installation_key("temps/installation-key-ref/v1");
        super::provider::LocalKeyProvider::new(
            DataKey::from_bytes(*self.master_key),
            &super::bytes_to_hex(&reference[..8]),
        )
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

    /// `service_with`, sealing new values for provider credentials with the key.
    fn sealing_with(id: &str) -> EncryptionService {
        let service = EncryptionService::new(KEY).unwrap();
        let id = KeyId::parse(id).unwrap();
        let mut ring = KeyRing::default();
        let purpose = KeyPurpose::ProviderCredentials;
        ring.insert(id.clone(), purpose, DataKey::generate().unwrap());
        ring.activate(purpose, id);
        service.install_data_keys(ring);
        service
    }

    #[test]
    fn a_text_that_only_starts_like_a_sealed_value_is_none() {
        let service = sealing_with("k1");
        let placed = service.encrypt_in("webhooks.secret", b"").unwrap();
        let unplaced = service.encrypt(b"secret").unwrap();
        let in_document = service
            .encrypt_in("settings.data/geo", b"a longer secret")
            .unwrap();
        for value in [&placed, &unplaced, &in_document] {
            assert_eq!(sealed_at_start(value), Some(value.as_str()));
            assert!(EncryptionService::is_sealed_with_data_key(value), "{value}");
            let within = format!("{value}\", and more");
            assert_eq!(sealed_at_start(&within), Some(value.as_str()));
            assert!(!EncryptionService::is_sealed_with_data_key(&within));
        }
        let body = "QUJD".repeat(10);
        for text in [
            "tk1:",
            "tk1:k1",
            "tk1:k1:",
            "tk1:k1:a note about this key",
            "tk1:k1:webhooks.secret:",
            "tk1:k1:webhooks.secret:QUJD",
            &format!("tk1:k1:not a place:{body}"),
            &format!("tk1:k1:noplace:{body}"),
            &format!("tk1:k1:.secret:{body}"),
            &format!("tk1:K1:{body}"),
            &format!("tk1::{body}"),
            &body,
        ] {
            assert_eq!(sealed_at_start(text), None, "{text}");
            assert!(!EncryptionService::is_sealed_with_data_key(text), "{text}");
        }
        // The end of a value that was cut off is not base64.
        assert!(!EncryptionService::is_sealed_with_data_key(&format!(
            "tk1:k1:{body}A"
        )));
    }

    #[test]
    fn while_the_data_keys_are_gone_nothing_is_sealed_and_everything_opens() {
        let service = sealing_with("k1");
        let id = KeyId::parse("k1").unwrap();
        let sealed = service.encrypt_in("webhooks.secret", b"secret").unwrap();
        assert_eq!(service.stored_data_keys(), StoredDataKeys::Complete);
        assert!(service.set_stored_data_keys(StoredDataKeys::Gone));
        assert!(
            !service.set_stored_data_keys(StoredDataKeys::Gone),
            "it was known"
        );
        assert_eq!(service.stored_data_keys(), StoredDataKeys::Gone);
        for refused in [
            service.encrypt_in("webhooks.secret", b"x"),
            service.encrypt(b"x"),
            service.encrypt_for(KeyPurpose::Certificates, b"x"),
            service.encrypt_with_data_key(&id, b"x"),
            service.create_project_data_key(1, "key"),
        ] {
            let error = refused.unwrap_err();
            assert!(matches!(error, EncryptionError::DataKeysGone));
            assert!(error.to_string().starts_with("Nothing was saved"));
        }
        assert_eq!(
            service.decrypt_in("webhooks.secret", &sealed).unwrap(),
            b"secret"
        );
        assert!(service.set_stored_data_keys(StoredDataKeys::Damaged));
        assert!(matches!(
            service.encrypt(b"x"),
            Err(EncryptionError::DataKeysDamaged)
        ));
        assert!(service.set_stored_data_keys(StoredDataKeys::Complete));
        service.encrypt(b"x").unwrap();
    }

    #[test]
    fn the_keys_in_use_are_those_a_start_needs() {
        assert!(KeyRing::default().in_use().is_empty());
        let mut ring = KeyRing::default();
        let (derivation, sealing) = (KeyId::parse("d1").unwrap(), KeyId::parse("k1").unwrap());
        let key = || DataKey::from_bytes([7; 32]);
        ring.insert(derivation.clone(), KeyPurpose::Derivation, key());
        assert!(ring.in_use().is_empty(), "the installation key seals");
        ring.insert(sealing.clone(), KeyPurpose::Certificates, key());
        ring.activate(KeyPurpose::Certificates, sealing.clone());
        assert_eq!(ring.in_use(), [sealing.clone(), derivation.clone()]);
        for id in [&sealing, &derivation] {
            assert!(ring.matches_check_value(id, &key().check_value(id)));
            assert!(!ring.matches_check_value(id, "another"));
        }
        let unknown = KeyId::parse("k2").unwrap();
        ring.activate(KeyPurpose::NodeCredentials, unknown.clone());
        assert_eq!(ring.in_use().len(), 2, "one that is not open is not used");
        assert!(!ring.matches_check_value(&unknown, &key().check_value(&unknown)));
    }

    #[test]
    fn a_value_opens_only_in_the_column_it_was_sealed_for() {
        let service = sealing_with("p1");
        let secret_key = "s3_sources.secret_key";
        let sealed = service.encrypt_string_in(secret_key, "secret").unwrap();
        assert!(
            sealed.starts_with("tk1:p1:s3_sources.secret_key:"),
            "{sealed}"
        );
        assert_eq!(service.decrypt_in(secret_key, &sealed).unwrap(), b"secret");
        assert_eq!(
            EncryptionService::place_of(&sealed).unwrap(),
            Some(secret_key)
        );
        // A reader that does not say where it reads still opens it.
        assert_eq!(service.decrypt_string(&sealed).unwrap(), "secret");

        let webhook = "webhooks.secret";
        assert!(matches!(
            service.decrypt_in(webhook, &sealed),
            Err(EncryptionError::WrongPlace { sealed_for, read_from })
                if sealed_for == secret_key && read_from == webhook
        ));
        // The name is authenticated: it cannot be changed or left out.
        for forged in [
            sealed.replace(secret_key, webhook),
            sealed.replace("s3_sources.secret_key:", ""),
        ] {
            assert!(matches!(
                service.decrypt_in(webhook, &forged),
                Err(EncryptionError::Decrypt)
            ));
        }
        // Nor can one be given to a value that has none.
        let unnamed = service.encrypt_string("secret").unwrap();
        let named = unnamed.replace("tk1:p1:", "tk1:p1:webhooks.secret:");
        assert!(matches!(
            service.decrypt_in(webhook, &named),
            Err(EncryptionError::Decrypt)
        ));
    }

    #[test]
    fn a_value_sealed_with_a_key_for_something_else_does_not_open_in_a_column() {
        let service = EncryptionService::new(KEY).unwrap();
        let mut ring = KeyRing::default();
        for (id, purpose) in [
            ("c1", KeyPurpose::Certificates),
            ("p1", KeyPurpose::ProviderCredentials),
            ("e1", KeyPurpose::EnvironmentSecrets),
        ] {
            let id = KeyId::parse(id).unwrap();
            ring.insert(id.clone(), purpose, DataKey::generate().unwrap());
            ring.activate(purpose, id);
        }
        service.install_data_keys(ring);
        let certificate = service
            .encrypt_string_for(KeyPurpose::Certificates, "private key")
            .unwrap();
        for place in ["webhooks.secret", "agent_secrets.encrypted_value"] {
            assert!(matches!(
                service.decrypt_in(place, &certificate),
                Err(EncryptionError::WrongPurpose { .. })
            ));
        }
        assert!(service
            .decrypt_in("domains.private_key", &certificate)
            .is_ok());
        // Its writer did not name the column.
        let unnamed = service.encrypt_string("secret").unwrap();
        for place in ["webhooks.secret", "agent_secrets.encrypted_value"] {
            assert_eq!(service.decrypt_in(place, &unnamed).unwrap(), b"secret");
        }
    }

    #[test]
    fn once_data_keys_are_required_a_missing_one_is_an_error() {
        let service = EncryptionService::new(KEY).unwrap();
        let old = service.encrypt_string("old").unwrap();
        let mut ring = KeyRing::default();
        ring.require_data_keys();
        service.install_data_keys(ring);
        for sealed in [
            service.encrypt_string("x"),
            service.encrypt_string_in("webhooks.secret", "x"),
            service.encrypt_string_for(KeyPurpose::Certificates, "x"),
        ] {
            assert!(matches!(
                sealed,
                Err(EncryptionError::NoActiveDataKey { .. })
            ));
        }
        assert_eq!(service.decrypt_string(&old).unwrap(), "old");
    }

    #[test]
    fn before_data_keys_a_value_for_a_column_keeps_the_format_older_releases_read() {
        let service = EncryptionService::new(KEY).unwrap();
        let sealed = service
            .encrypt_string_in("webhooks.secret", "secret")
            .unwrap();
        assert!(!sealed.contains(':'));
        assert_eq!(service.decrypt_string(&sealed).unwrap(), "secret");
        assert_eq!(
            service.decrypt_in("webhooks.secret", &sealed).unwrap(),
            b"secret"
        );
        assert!(matches!(
            service.encrypt_string_in("webhooks.name", "secret"),
            Err(EncryptionError::UnknownPlace { .. })
        ));
    }

    #[tokio::test]
    async fn a_value_with_an_unknown_key_asks_for_the_new_keys() {
        let sealed = sealing_with("p1").encrypt_string("x").unwrap();
        let service = EncryptionService::new(KEY).unwrap();
        assert!(service.decrypt(&sealed).is_err());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.data_key_missing(),
        )
        .await
        .expect("it was told");
    }

    #[test]
    fn a_new_value_is_sealed_with_the_active_key_of_its_purpose() {
        let service = EncryptionService::new(KEY).unwrap();
        let mut ring = KeyRing::default();
        for (id, purpose) in [
            ("c1", KeyPurpose::Certificates),
            ("c2", KeyPurpose::Certificates),
            ("p1", KeyPurpose::ProviderCredentials),
        ] {
            let id = KeyId::parse(id).unwrap();
            ring.insert(id, purpose, DataKey::generate().unwrap());
        }
        service.install_data_keys(ring.clone());
        let certificates = KeyPurpose::Certificates;
        // Open keys alone change nothing.
        let sealed = service.encrypt_string_for(certificates, "x").unwrap();
        assert_eq!(EncryptionService::data_key_of(&sealed).unwrap(), None);

        ring.activate(certificates, KeyId::parse("c2").unwrap());
        ring.activate(KeyPurpose::ProviderCredentials, KeyId::parse("p1").unwrap());
        service.install_data_keys(ring);
        for (sealed, key) in [
            (service.encrypt_string_for(certificates, "x"), Some("c2")),
            (service.encrypt_string("x"), Some("p1")),
            (
                service.encrypt_string_for(KeyPurpose::EnvironmentSecrets, "x"),
                None,
            ),
        ] {
            let sealed = sealed.unwrap();
            let named = EncryptionService::data_key_of(&sealed).unwrap();
            assert_eq!(named.as_ref().map(KeyId::as_str), key);
            assert_eq!(service.decrypt_string(&sealed).unwrap(), "x");
        }
        let bound = service
            .encrypt_for_with_aad(certificates, b"x", b"row 1")
            .unwrap();
        assert!(service.decrypt_with_aad(&bound, b"row 2").is_err());
        assert_eq!(service.decrypt_with_aad(&bound, b"row 1").unwrap(), b"x");
    }

    #[test]
    fn an_active_key_that_is_not_open_is_never_replaced_by_the_installation_key() {
        let service = EncryptionService::new(KEY).unwrap();
        let mut ring = KeyRing::default();
        ring.activate(KeyPurpose::ProviderCredentials, KeyId::parse("p1").unwrap());
        service.install_data_keys(ring);
        assert!(matches!(
            service.encrypt_string("x"),
            Err(EncryptionError::UnknownDataKey { .. })
        ));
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

    #[test]
    fn a_check_value_recognizes_its_key_and_no_other() {
        let id = KeyId::parse("k1").unwrap();
        let key = DataKey::from_bytes([7; 32]);
        let check = key.check_value(&id);
        assert_eq!(check.len(), 32);
        assert!(key.matches_check_value(&id, &check));
        assert!(DataKey::from_bytes([7; 32]).is_same_as(&key));

        let other = DataKey::from_bytes([8; 32]);
        assert!(!other.matches_check_value(&id, &check));
        assert!(!other.is_same_as(&key));
        assert!(!key.matches_check_value(&KeyId::parse("k2").unwrap(), &check));
        for damaged in ["", &check[..31]] {
            assert!(!key.matches_check_value(&id, damaged));
        }
    }

    #[test]
    fn a_ring_knows_the_keys_it_holds() {
        let (sealing, derivation) = (KeyId::parse("s1").unwrap(), KeyId::parse("d1").unwrap());
        let mut ring = KeyRing::default();
        assert!(!ring.contains(&sealing) && !ring.contains(&derivation));
        ring.insert(
            sealing.clone(),
            KeyPurpose::Certificates,
            DataKey::generate().unwrap(),
        );
        ring.insert(
            derivation.clone(),
            KeyPurpose::Derivation,
            DataKey::generate().unwrap(),
        );
        assert!(ring.contains(&sealing) && ring.contains(&derivation));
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
        ] {
            assert!(!printed.contains(KEY));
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
