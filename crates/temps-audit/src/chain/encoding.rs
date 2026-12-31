// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The canonical, versioned bytes behind every hash in the chain.
//!
//! Version 1 encodes a record as its domain string followed by its fields, in
//! a fixed order. A field is one byte, `0` when it has no value, or `1`, its
//! length as eight big-endian bytes and its UTF-8 text. Lengths make the
//! encoding unambiguous: no content can move from one field into the next.
//! Integers are decimal, hashes are lowercase hex and times are RFC 3339 in
//! UTC with microseconds: exactly the text an export carries, so a copy can be
//! recomputed without this code. ADR-139 lists the fields.
//!
//! Changing anything here needs a new version, and version 1 has to stay
//! readable for the links already written with it.

use super::ChainError;
use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub(crate) type Hash = [u8; 32];

/// The version new links are written with.
pub(crate) const ENCODING_VERSION: i16 = 1;

/// What the first link of a chain names as its predecessor.
pub(crate) const GENESIS: Hash = [0; 32];

const ROW_DOMAIN: &str = "temps-audit-row-v1";
const ENTRY_DOMAIN: &str = "temps-audit-entry-v1";
const ENTRY_SEAL_DOMAIN: &str = "temps-audit-entry-seal-v1";
const EXPIRED_SEAL_DOMAIN: &str = "temps-audit-expired-seal-v1";
const HEAD_SEAL_DOMAIN: &str = "temps-audit-head-seal-v1";

/// A time as it is hashed and exported. PostgreSQL stores microseconds.
pub(crate) fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn encode(domain: &str, fields: &[Option<&str>]) -> Vec<u8> {
    let length = fields
        .iter()
        .flatten()
        .map(|field| field.len() + 9)
        .sum::<usize>();
    let mut bytes = Vec::with_capacity(domain.len() + fields.len() + length);
    bytes.extend_from_slice(domain.as_bytes());
    for field in fields {
        match field {
            None => bytes.push(0),
            Some(text) => {
                bytes.push(1);
                bytes.extend_from_slice(&(text.len() as u64).to_be_bytes());
                bytes.extend_from_slice(text.as_bytes());
            }
        }
    }
    bytes
}

/// The content of an audit row. The payload is represented by its own SHA-256,
/// so the database can hash it and large payloads never reach this process.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RowContent<'a> {
    pub id: i32,
    pub operation_type: &'a str,
    pub user_id: Option<i32>,
    pub user_agent: &'a str,
    pub ip_address: Option<&'a str>,
    pub audit_date: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub data_sha256: &'a [u8],
}

impl RowContent<'_> {
    pub(crate) fn hash(&self) -> Hash {
        let user_id = self.user_id.map(|id| id.to_string());
        Sha256::digest(encode(
            ROW_DOMAIN,
            &[
                Some(&self.id.to_string()),
                Some(self.operation_type),
                user_id.as_deref(),
                Some(self.user_agent),
                self.ip_address,
                Some(&timestamp(self.audit_date)),
                Some(&timestamp(self.created_at)),
                Some(&hex::encode(self.data_sha256)),
            ],
        ))
        .into()
    }
}

/// What an entry's hash commits to: its place in the chain, the row's content,
/// and the facts verification needs once the row or its actor is gone.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EntryContent<'a> {
    pub seq: i64,
    pub prev_hash: &'a [u8],
    pub audit_log_id: i32,
    pub user_id: Option<i32>,
    pub operation_type: &'a str,
    pub audit_date: DateTime<Utc>,
    pub content_hash: &'a [u8],
    pub sealed_at: DateTime<Utc>,
}

impl EntryContent<'_> {
    pub(crate) fn hash(&self) -> Hash {
        let user_id = self.user_id.map(|id| id.to_string());
        Sha256::digest(encode(
            ENTRY_DOMAIN,
            &[
                Some(&self.seq.to_string()),
                Some(&hex::encode(self.prev_hash)),
                Some(&self.audit_log_id.to_string()),
                user_id.as_deref(),
                Some(self.operation_type),
                Some(&timestamp(self.audit_date)),
                Some(&hex::encode(self.content_hash)),
                Some(&timestamp(self.sealed_at)),
            ],
        ))
        .into()
    }
}

/// A run of entries whose rows retention removed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExpiredRun<'a> {
    pub seq: i64,
    pub last_seq: i64,
    pub operation_type: &'a str,
    /// The newest event in the run.
    pub audit_date: DateTime<Utc>,
    pub prev_hash: &'a [u8],
    /// Hash of the run's last entry, which the next link names.
    pub hash: &'a [u8],
    pub sealed_at: DateTime<Utc>,
}

/// The end of the chain, and where it starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Head<'a> {
    pub seq: i64,
    pub hash: &'a [u8],
    pub predates_max_id: i32,
    pub started_at: DateTime<Utc>,
}

/// The chain's HMAC key. Every kind of seal has its own domain, so a seal
/// copied from one place cannot stand in for another.
pub(crate) struct SigningKey(Hash);

impl SigningKey {
    pub(crate) fn new(key: Hash) -> Self {
        Self(key)
    }

    fn mac(&self, domain: &str, fields: &[Option<&str>]) -> Result<Hmac<Sha256>, ChainError> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.0).map_err(|error| ChainError::KeyUnusable {
                reason: error.to_string(),
            })?;
        mac.update(&encode(domain, fields));
        Ok(mac)
    }

    fn entry_mac(&self, hash: &[u8]) -> Result<Hmac<Sha256>, ChainError> {
        self.mac(ENTRY_SEAL_DOMAIN, &[Some(&hex::encode(hash))])
    }

    fn expired_mac(&self, run: &ExpiredRun<'_>) -> Result<Hmac<Sha256>, ChainError> {
        self.mac(
            EXPIRED_SEAL_DOMAIN,
            &[
                Some(&run.seq.to_string()),
                Some(&run.last_seq.to_string()),
                Some(run.operation_type),
                Some(&timestamp(run.audit_date)),
                Some(&hex::encode(run.prev_hash)),
                Some(&hex::encode(run.hash)),
                Some(&timestamp(run.sealed_at)),
            ],
        )
    }

    fn head_mac(&self, head: &Head<'_>) -> Result<Hmac<Sha256>, ChainError> {
        self.mac(
            HEAD_SEAL_DOMAIN,
            &[
                Some(&head.seq.to_string()),
                Some(&hex::encode(head.hash)),
                Some(&head.predates_max_id.to_string()),
                Some(&timestamp(head.started_at)),
            ],
        )
    }

    pub(crate) fn seal_entry(&self, hash: &[u8]) -> Result<Hash, ChainError> {
        Ok(self.entry_mac(hash)?.finalize().into_bytes().into())
    }

    pub(crate) fn seal_expired(&self, run: &ExpiredRun<'_>) -> Result<Hash, ChainError> {
        Ok(self.expired_mac(run)?.finalize().into_bytes().into())
    }

    pub(crate) fn seal_head(&self, head: &Head<'_>) -> Result<Hash, ChainError> {
        Ok(self.head_mac(head)?.finalize().into_bytes().into())
    }

    pub(crate) fn accepts_entry(&self, hash: &[u8], seal: &[u8]) -> Result<bool, ChainError> {
        Ok(self.entry_mac(hash)?.verify_slice(seal).is_ok())
    }

    pub(crate) fn accepts_expired(
        &self,
        run: &ExpiredRun<'_>,
        seal: &[u8],
    ) -> Result<bool, ChainError> {
        Ok(self.expired_mac(run)?.verify_slice(seal).is_ok())
    }

    pub(crate) fn accepts_head(&self, head: &Head<'_>, seal: &[u8]) -> Result<bool, ChainError> {
        Ok(self.head_mac(head)?.verify_slice(seal).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn row<'a>(data_sha256: &'a [u8]) -> RowContent<'a> {
        RowContent {
            id: 42,
            operation_type: "FIXTURE_CREATED",
            user_id: Some(7),
            user_agent: "fixture/1.0 ünïcode",
            ip_address: None,
            audit_date: Utc.timestamp_micros(1_798_000_000_123_456).unwrap(),
            created_at: Utc.timestamp_micros(1_798_000_000_123_456).unwrap(),
            data_sha256,
        }
    }

    /// Version 1 is a stored format. The CLI recomputes the same values from
    /// an export (`apps/temps-cli/src/commands/audit/chain.test.ts`). If this
    /// fails, add a version instead of updating the value.
    #[test]
    fn version_1_hashes_do_not_change() {
        let data = Sha256::digest(br#"{"resource_id":"fixture"}"#);
        let content = row(&data).hash();
        let entry = EntryContent {
            seq: 1,
            prev_hash: &GENESIS,
            audit_log_id: 42,
            user_id: Some(7),
            operation_type: "FIXTURE_CREATED",
            audit_date: Utc.timestamp_micros(1_798_000_000_123_456).unwrap(),
            content_hash: &content,
            sealed_at: Utc.timestamp_micros(1_798_000_001_000_000).unwrap(),
        }
        .hash();
        assert_eq!(
            hex::encode(content),
            "6be013415351a94612b1d75de09eebe1a561495571030ee743b07c459bfcce6a"
        );
        assert_eq!(
            hex::encode(entry),
            "842da01f8a5aa28a9aa7f1662e032f6404db1932e61e76b3588b863a22b3e8a8"
        );
        assert_eq!(
            hex::encode(SigningKey::new([7; 32]).seal_entry(&entry).unwrap()),
            "cb0f83815f5919293e69308d4b42d037ed81ab10603396874e9de11502596c05"
        );
    }

    #[test]
    fn every_field_changes_the_row_hash() {
        let data = Sha256::digest(b"{}");
        let other = Sha256::digest(b"{ }");
        let base = row(&data);
        let changed = [
            RowContent { id: 43, ..base },
            RowContent {
                operation_type: "FIXTURE_DELETED",
                ..base
            },
            RowContent {
                user_id: Some(8),
                ..base
            },
            RowContent {
                user_id: None,
                ..base
            },
            RowContent {
                user_agent: "",
                ..base
            },
            RowContent {
                ip_address: Some("203.0.113.1"),
                ..base
            },
            RowContent {
                ip_address: Some(""),
                ..base
            },
            RowContent {
                audit_date: base.audit_date + chrono::Duration::microseconds(1),
                ..base
            },
            RowContent {
                created_at: base.created_at + chrono::Duration::microseconds(1),
                ..base
            },
            RowContent {
                data_sha256: &other,
                ..base
            },
        ];
        let mut hashes: Vec<_> = changed.iter().map(RowContent::hash).collect();
        hashes.push(base.hash());
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), changed.len() + 1);
    }

    #[test]
    fn text_cannot_move_between_fields() {
        assert_ne!(
            encode("d", &[Some("ab"), Some("c")]),
            encode("d", &[Some("a"), Some("bc")])
        );
        assert_ne!(encode("d", &[None]), encode("d", &[Some("")]));
    }

    #[test]
    fn a_seal_is_bound_to_its_key_and_its_kind() {
        let key = SigningKey::new([1; 32]);
        let seal = key.seal_entry(&[9; 32]).unwrap();
        assert!(key.accepts_entry(&[9; 32], &seal).unwrap());
        assert!(!key.accepts_entry(&[8; 32], &seal).unwrap());
        assert!(!SigningKey::new([2; 32])
            .accepts_entry(&[9; 32], &seal)
            .unwrap());
        let head = Head {
            seq: 1,
            hash: &[9; 32],
            predates_max_id: 0,
            started_at: Utc.timestamp_micros(0).unwrap(),
        };
        assert!(!key.accepts_head(&head, &seal).unwrap());
        assert!(!key.accepts_entry(&[9; 32], &[]).unwrap());
    }
}
