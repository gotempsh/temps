// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An administrator decides that this server's encryption key stays, although it is
//! not clear that it is the right one.
//!
//! It puts the key on record as the first start of an installation does. It
//! never takes the place of one that is on record, and no stored value changes:
//! what does not open has to be entered again.

use futures::future::BoxFuture;
use sea_orm::{ConnectionTrait, DatabaseTransaction, TransactionTrait};
use temps_core::saves::Saves;

use super::{database, refuse_unasked_move, store_first, DataKeyError, DataKeys, Unopened};
use crate::installation_key_check::{judge, KeyEvidence, Unclear};
use crate::installation_key_doubt::{self, InstallationKeyStatus};

/// The key in doubt, and what speaks against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptKey {
    /// The key's fingerprint.
    pub key_ref: String,
    /// How many secrets it was tried on and opened, and some of the columns with
    /// others.
    pub secrets_opened: i32,
    pub secrets_tried: i32,
    pub unopened: Vec<String>,
    /// Some of the places with values nobody can judge.
    pub not_judged: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum KeepKeyError {
    #[error(
        "This server runs with the encryption key {own}, and not with {seen}, the one this was \
         decided for. Look at it again"
    )]
    AnotherKeySeen { own: String, seen: String },
    #[error(
        "The encryption key {key_ref} is on record as the one of this installation already, or \
         another one is, and a key on record is not replaced"
    )]
    OnRecord { key_ref: String },
    #[error("The encryption key {key_ref} is not in doubt, so there is nothing to decide")]
    NotInDoubt { key_ref: String },
    #[error(
        "Secrets in this database are encrypted with data keys, and not all of those open with \
         the encryption key {key_ref}, so this server could not start with it on record. Put the \
         original encryption_key file back. If this is the original, restore the rows of \
         encryption_data_keys and encryption_data_key_wraps from a backup"
    )]
    DataKeysDoNotOpen { key_ref: String },
    #[error("the decision was not recorded in the audit log, so nothing was changed: {0}")]
    Audit(#[from] temps_core::AuditError),
    #[error(transparent)]
    DataKey(#[from] DataKeyError),
}

impl DataKeys {
    /// The fingerprint of the key this process runs with.
    pub fn own_key(&self) -> String {
        installation_key_doubt::own_key(&self.encryption)
    }

    /// Whether this process encrypts with its key although another one is on record,
    /// because an operator started it in spite of that.
    pub fn is_in_spite_of_the_record(&self) -> bool {
        self.encryption.saves() == Saves::InSpiteOfTheRecord
    }

    /// The key of this process with what a person has to know before they keep it,
    /// or why there is nothing to decide.
    pub async fn key_in_doubt(&self) -> Result<KeptKey, KeepKeyError> {
        self.doubt(self.db.as_ref()).await?;
        // Tried again now: what is noted can be about another server's key.
        let evidence = judge(self.db.as_ref(), &self.encryption)
            .await
            .map_err(database(
                "checking the encryption key before deciding about",
            ))?
            .evidence;
        let count = |number: usize| i32::try_from(number).unwrap_or(i32::MAX);
        // What spoke against it can be gone since the start that noted it.
        let unclear = match evidence {
            KeyEvidence::Unclear(unclear) => unclear,
            KeyEvidence::NothingStored | KeyEvidence::Opens => Unclear::default(),
        };
        Ok(KeptKey {
            key_ref: self.own_key(),
            secrets_opened: count(unclear.opened),
            secrets_tried: count(unclear.tried),
            unopened: unclear.columns,
            not_judged: unclear.not_judged,
        })
    }

    /// Fails unless the key of this process is in doubt and none is on record.
    async fn doubt(&self, db: &impl ConnectionTrait) -> Result<(), KeepKeyError> {
        let key_ref = self.own_key();
        let doubt = match installation_key_doubt::status(db, &self.encryption)
            .await
            .map_err(database("deciding about"))?
        {
            InstallationKeyStatus::DoesNotFit(Some(doubt)) => doubt,
            InstallationKeyStatus::Confirmed | InstallationKeyStatus::DoesNotFit(None) => {
                return Err(KeepKeyError::OnRecord { key_ref })
            }
            InstallationKeyStatus::NotConfirmed => {
                return Err(KeepKeyError::NotInDoubt { key_ref })
            }
        };
        // The doubt can be about another server's key only.
        let keys = serde_json::from_value::<Vec<String>>(doubt.key_refs.clone());
        if keys.is_ok_and(|keys| keys.contains(&key_ref)) {
            Ok(())
        } else {
            Err(KeepKeyError::NotInDoubt { key_ref })
        }
    }

    /// Fails when data keys seal the secrets of this installation and this process
    /// cannot open them: its key is another one, or their rows are gone.
    async fn require_data_keys_in_use(&self) -> Result<(), KeepKeyError> {
        if !self.is_sealing().await? {
            return Ok(());
        }
        self.open(Unopened::Report).await?;
        if self.encryption.data_keys().seals_every_purpose() {
            return Ok(());
        }
        Err(KeepKeyError::DataKeysDoNotOpen {
            key_ref: self.own_key(),
        })
    }

    /// Put this server's key on record in spite of the doubt. `seen` is the
    /// fingerprint of the key the person looked at. `record` writes the audit
    /// entry in the same transaction: there is no decision without one.
    pub async fn keep_key<T, R>(&self, seen: &str, record: R) -> Result<T, KeepKeyError>
    where
        T: Send,
        R: for<'t> FnOnce(
                KeptKey,
                &'t DatabaseTransaction,
            ) -> BoxFuture<'t, Result<T, temps_core::AuditError>>
            + Send,
    {
        let own = self.own_key();
        if own != seen {
            return Err(KeepKeyError::AnotherKeySeen {
                own,
                seen: seen.to_string(),
            });
        }
        // All of this can take a while, so it comes before the lock.
        let kept = self.key_in_doubt().await?;
        // As at a start: naming a provider does not move an installation to it.
        refuse_unasked_move(self.db.as_ref(), self.provider.as_ref()).await?;
        self.require_data_keys_in_use().await?;
        let first = self.first_key().await?;
        let failed = database("deciding about");
        let transaction = self.db.begin().await.map_err(&failed)?;
        // A start that judges its own key waits, and then finds this decision.
        installation_key_doubt::lock(&transaction)
            .await
            .map_err(&failed)?;
        self.doubt(&transaction).await?;
        if !store_first(&transaction, vec![first]).await? {
            return Err(KeepKeyError::OnRecord { key_ref: own });
        }
        let recorded = record(kept, &transaction).await?;
        transaction.commit().await.map_err(&failed)?;
        self.encryption.set_saves(Saves::OnRecord);
        // It is decided, whether or not the key opens here at once.
        if let Err(error) = self.open(Unopened::Report).await {
            tracing::warn!(%error, "The data keys are opened within a minute");
        }
        Ok(recorded)
    }
}

#[cfg(test)]
mod tests;
