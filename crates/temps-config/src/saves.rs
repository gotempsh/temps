// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tells the [`EncryptionService`] of this process what it may encrypt
//! ([`temps_core::saves`]).
//!
//! It is found out once per start, with the judgement of the key. After that,
//! only what is on record can change it: an administrator keeps a key, on this
//! server or another one that shares the database.

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use temps_core::saves::Saves;
use temps_core::EncryptionService;
use tracing::error;

use crate::installation_key_check::{judge, KeyEvidence};
use crate::installation_key_doubt::{own_key, recorded_keys};

/// At a start, once the key was judged. `opens_none_entered` is about a key in
/// doubt.
pub(crate) async fn settle(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    opens_none_entered: bool,
) -> Result<(), DbErr> {
    let recorded = recorded_keys(db).await?;
    let saves = if recorded.contains(&own_key(encryption)) {
        Saves::OnRecord
    } else if !recorded.is_empty() {
        match encryption.saves() {
            Saves::InSpiteOfTheRecord => Saves::InSpiteOfTheRecord,
            // Another server stored its key since this one looked.
            Saves::Open | Saves::OnRecord | Saves::OnlyMadeByTemps | Saves::Nothing => {
                Saves::Nothing
            }
        }
    } else if opens_none_entered {
        Saves::OnlyMadeByTemps
    } else {
        Saves::Open
    };
    encryption.set_saves(saves);
    Ok(())
}

/// For a command that saves a secret somebody entered, and exits: find out what
/// `encryption` may encrypt, as the start of a server does. It records no key and
/// notes no doubt.
pub async fn settle_for_command(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<(), DbErr> {
    let opens_none_entered = if recorded_keys(db).await?.is_empty() {
        let judgement = judge(db, encryption).await?;
        matches!(judgement.evidence, KeyEvidence::Unclear(_)) && judgement.opens_none_entered
    } else {
        false
    };
    settle(db, encryption, opens_none_entered).await
}

/// An administrator starts this process although the key on record may be another
/// one (`--start-with-unopened-data-keys`). It then works with what is entered
/// again, as long as a lost key on record cannot be replaced.
pub(crate) async fn start_in_spite_of_the_record(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<(), DbErr> {
    let recorded = recorded_keys(db).await?;
    if !recorded.is_empty() && !recorded.contains(&own_key(encryption)) {
        encryption.set_saves(Saves::InSpiteOfTheRecord);
    }
    Ok(())
}

/// Whether a key can still be put on record, so that it is worth to look.
pub(crate) fn is_in_doubt(encryption: &EncryptionService) -> bool {
    match encryption.saves() {
        Saves::Open | Saves::OnlyMadeByTemps => true,
        Saves::OnRecord | Saves::InSpiteOfTheRecord | Saves::Nothing => false,
    }
}

/// While the server runs: what is on record now decides.
pub(crate) async fn refresh(
    db: &impl ConnectionTrait,
    encryption: &EncryptionService,
) -> Result<(), DbErr> {
    if !is_in_doubt(encryption) {
        return Ok(());
    }
    let recorded = recorded_keys(db).await?;
    if recorded.contains(&own_key(encryption)) {
        encryption.set_saves(Saves::OnRecord);
    } else if !recorded.is_empty() {
        encryption.set_saves(Saves::Nothing);
        error!(
            "Another encryption key than this server's was put on record as the one of this \
             installation, so this server encrypts nothing any more. Give it that encryption_key \
             file and restart it"
        );
    }
    Ok(())
}
