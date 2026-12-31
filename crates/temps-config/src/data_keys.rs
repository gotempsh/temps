// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Opens the data keys stored in the database, so a process can read values
//! that name one (`temps_core::data_keys`).
//!
//! Called once when a process has its database connection and before it reads
//! an encrypted value, then on an interval, so a key added by another process
//! opens here without a restart. No request waits for it.
//!
//! A key is unwrapped once and then stays open until the process ends: a
//! refresh only adds keys, so a provider that stops answering takes nothing
//! away from a running process.
//!
//! A key that does not open stops the start ([`Unopened::Refuse`]). The process
//! would otherwise derive names and signatures from the wrong key, and fail on
//! every value the closed key sealed, without anybody having asked for that. An
//! administrator can ask for it ([`Unopened::Report`]).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::installation_key_check::{judge, KeyEvidence, Unclear};
use crate::installation_key_doubt;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, Statement, TransactionTrait,
};
use temps_core::data_keys::{DataKey, KeyId, KeyPurpose};
use temps_core::key_provider::{
    InstallationId, KeyBinding, KeyProvider, KeyProviderError, KeyRef, WrappedKey,
};
use temps_core::{EncryptionError, EncryptionService};
use temps_entities::{encryption_data_key_wraps, encryption_data_keys, encryption_installation};
use tracing::{error, info, warn};

pub mod keep;

/// How soon a process opens a key another one added.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// How soon a server whose key is in doubt notices what was decided on another
/// one, where no request makes it look.
const DOUBT_INTERVAL: Duration = Duration::from_secs(5);

/// When to give up on a provider that ignores its own limit.
pub(crate) const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum DataKeyError {
    #[error("database error while {operation} the data keys: {source}")]
    Database {
        operation: &'static str,
        source: DbErr,
    },

    #[error("could not create the {purpose} data key: {source}")]
    Create {
        purpose: &'static str,
        source: EncryptionError,
    },

    #[error(
        "the database has no usable installation id (table encryption_installation), so its data \
         keys cannot be opened"
    )]
    NoInstallationId,

    #[error("could not wrap data key {key_id} ({purpose}) with {key_ref}: {source}")]
    Wrap {
        key_id: KeyId,
        purpose: &'static str,
        key_ref: KeyRef,
        source: Box<KeyProviderError>,
    },

    #[error("could not open data key {key_id} ({purpose}) with {key_ref}: {source}")]
    Unwrap {
        key_id: KeyId,
        purpose: &'static str,
        key_ref: KeyRef,
        source: Box<KeyProviderError>,
    },

    #[error(
        "{key_ref} opened data key {key_id} ({purpose}) as a different key than the one this \
         installation uses, so it is not used"
    )]
    DifferentKey {
        key_id: KeyId,
        purpose: &'static str,
        key_ref: KeyRef,
    },

    #[error(
        "data key {key_id} ({purpose}) is not protected by {key_ref}, the key this process runs \
         with"
    )]
    NotProtected {
        key_id: KeyId,
        purpose: &'static str,
        key_ref: KeyRef,
    },

    #[error(
        "{key_ref} does not protect the keys of this installation: it was in use before the key \
         provider file named a provider, and naming one does not move it. Remove the key provider \
         file to start with the installation key, as before"
    )]
    NotMoved { key_ref: KeyRef },

    #[error(
        "this server's encryption key ({key_ref}) is not the one this installation uses, so \
         stored values encrypted with that one cannot be read"
    )]
    OtherInstallationKey { key_ref: KeyRef },
}

fn database(operation: &'static str) -> impl Fn(DbErr) -> DataKeyError {
    move |source| DataKeyError::Database { operation, source }
}

impl DataKeyError {
    /// What the provider answered, when that is what went wrong.
    pub fn provider_error(&self) -> Option<&KeyProviderError> {
        match self {
            Self::Wrap { source, .. } | Self::Unwrap { source, .. } => Some(source),
            Self::Database { .. }
            | Self::Create { .. }
            | Self::NoInstallationId
            | Self::DifferentKey { .. }
            | Self::NotProtected { .. }
            | Self::NotMoved { .. }
            | Self::OtherInstallationKey { .. } => None,
        }
    }

    /// Whether a stored data key does not open with the key this process runs
    /// with.
    pub fn is_unopened_key(&self) -> bool {
        match self {
            Self::Unwrap { .. }
            | Self::DifferentKey { .. }
            | Self::NotProtected { .. }
            | Self::OtherInstallationKey { .. } => true,
            Self::Database { .. }
            | Self::Create { .. }
            | Self::NoInstallationId
            | Self::NotMoved { .. }
            | Self::Wrap { .. } => false,
        }
    }
}

/// What to do about a stored key that does not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unopened {
    /// Fail, and say which.
    Refuse,
    /// Go on without it, and log it.
    Report,
}

/// The stored keys, with what one provider sealed of each.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredKeys {
    installation: InstallationId,
    keys: Vec<StoredKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredKey {
    id: String,
    purpose: String,
    check_value: String,
    wrapped: Option<WrappedKey>,
}

/// What a process has open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenedKeys {
    pub opened: usize,
    /// Ids of keys that are stored and did not open here.
    pub unopened: Vec<String>,
}

/// The derivation key of an installation that has none, ready to be stored.
struct FirstKey {
    id: KeyId,
    check_value: String,
    wraps: Vec<(KeyRef, WrappedKey)>,
}

impl FirstKey {
    /// Store it and end the doubt; `false` when there is one already. Two control
    /// planes starting together both get here: the unique index keeps the first
    /// key, and the other adds nothing.
    async fn store(self, transaction: &DatabaseTransaction) -> Result<bool, DataKeyError> {
        let created_at = chrono::Utc::now();
        let stored = encryption_data_keys::Entity::insert(encryption_data_keys::ActiveModel {
            id: Set(self.id.to_string()),
            purpose: Set(KeyPurpose::Derivation.as_str().to_string()),
            check_value: Set(self.check_value),
            created_at: Set(created_at),
        })
        .on_conflict(OnConflict::new().do_nothing().to_owned())
        .exec_without_returning(transaction)
        .await
        .map_err(database("storing"))?;
        if stored == 0 {
            return Ok(false);
        }
        encryption_data_key_wraps::Entity::insert_many(self.wraps.into_iter().map(
            |(key_ref, wrapped)| encryption_data_key_wraps::ActiveModel {
                data_key_id: Set(self.id.to_string()),
                key_ref: Set(key_ref.to_string()),
                wrapped_key: Set(wrapped.as_str().to_string()),
                created_at: Set(created_at),
            },
        ))
        .exec_without_returning(transaction)
        .await
        .map_err(database("storing"))?;
        installation_key_doubt::clear(transaction)
            .await
            .map_err(database("storing"))?;
        Ok(true)
    }
}

/// Opens the stored data keys into one [`EncryptionService`].
#[derive(Clone)]
pub struct DataKeys {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    provider: Arc<dyn KeyProvider>,
    /// Why the key of this process was in doubt at its start. The noted doubt can
    /// be about another server's key.
    unclear: Arc<OnceLock<Unclear>>,
}

impl DataKeys {
    /// Keys protected by `provider`: the installation key `encryption` runs
    /// with, or the provider the installation's key provider file names.
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        provider: Arc<dyn KeyProvider>,
    ) -> Self {
        Self {
            db,
            encryption,
            provider,
            unclear: Arc::default(),
        }
    }

    /// What spoke against the key of this process at its start.
    pub fn unclear(&self) -> Option<&Unclear> {
        self.unclear.get()
    }

    /// Store the installation key as the derivation key, unless one is stored.
    /// Values Temps derives then survive a new installation key. Only the
    /// control plane does this, after its migrations.
    ///
    /// This is where the key is judged, once per start and before the start
    /// writes anything. Unless it clearly is the right one, it is not recorded: the
    /// process goes on without encrypting anything stored on its own
    /// ([`crate::installation_key_doubt`]), and a later start records the right
    /// one.
    ///
    /// The key is always wrapped with the installation key, and with the named
    /// provider's as well when there is one: an installation goes back to its
    /// key file by removing the key provider file, until an administrator
    /// removes that way back.
    pub async fn ensure_derivation_key(&self) -> Result<(), DataKeyError> {
        let opens_none_entered = self.record_right_key().await?;
        crate::saves::settle(self.db.as_ref(), &self.encryption, opens_none_entered)
            .await
            .map_err(database("finding out what may be encrypted before storing"))
    }

    /// Returns whether people entered secrets that are in doubt, and the key opens
    /// none of them.
    async fn record_right_key(&self) -> Result<bool, DataKeyError> {
        let purpose = KeyPurpose::Derivation;
        let exists = encryption_data_keys::Entity::find()
            .filter(encryption_data_keys::Column::Purpose.eq(purpose.as_str()))
            .one(self.db.as_ref())
            .await
            .map_err(database("reading"))?
            .is_some();
        if exists {
            return Ok(false);
        }
        refuse_unasked_move(self.db.as_ref(), self.provider.as_ref()).await?;
        let judgement = judge(self.db.as_ref(), &self.encryption)
            .await
            .map_err(database("checking the encryption key before storing"))?;
        if let KeyEvidence::Unclear(unclear) = &judgement.evidence {
            // Judged once per start, so there is no earlier answer to replace.
            let _ = self.unclear.set(unclear.clone());
            let values = judgement.values.as_deref();
            installation_key_doubt::note(self.db.as_ref(), &self.encryption, unclear, values)
                .await
                .map_err(database("noting that the encryption key is in doubt"))?;
            error!(
                key_ref = %self.encryption.local_key_provider().key_ref(),
                opened = unclear.opened,
                tried = unclear.tried,
                do_not_open = unclear.columns.join(", "),
                not_judged = unclear.not_judged.join(", "),
                "It is not clear whether this server's encryption key is the one the secrets in \
                 the database were encrypted with. Temps starts, but it records no key, encrypts \
                 nothing stored on its own and makes no cluster CA. If this is not the original \
                 encryption_key file, put that one back and restart. If it is, or the original \
                 is lost, an instance administrator can keep this one: in the console, or with \
                 `temps encryption-key keep` on this server"
            );
            return Ok(judgement.opens_none_entered);
        }
        let first = self.wrapped_installation_key().await?;
        let transaction = self.db.begin().await.map_err(database("storing"))?;
        // In the order of `keep_key`, or the two could wait for each other.
        installation_key_doubt::lock(&transaction)
            .await
            .map_err(database("storing"))?;
        first.store(&transaction).await?;
        transaction.commit().await.map_err(database("storing"))?;
        Ok(false)
    }

    /// The installation key, wrapped to be the first derivation key.
    async fn wrapped_installation_key(&self) -> Result<FirstKey, DataKeyError> {
        let purpose = KeyPurpose::Derivation;
        let id = KeyId::generate().map_err(|source| DataKeyError::Create {
            purpose: purpose.as_str(),
            source,
        })?;
        let key = self.encryption.original_derivation_key();
        let binding = KeyBinding::new(installation_id(&self.db).await?, id.clone(), purpose);
        let local = self.encryption.local_key_provider();
        let mut wraps = vec![(local.key_ref().clone(), wrap(&local, &key, &binding).await?)];
        if self.provider.key_ref() != local.key_ref() {
            let provider = self.provider.as_ref();
            wraps.push((
                provider.key_ref().clone(),
                wrap(provider, &key, &binding).await?,
            ));
        }
        Ok(FirstKey {
            check_value: key.check_value(&id),
            id,
            wraps,
        })
    }

    /// Open every stored key that is not open yet and hand it to the encryption
    /// service.
    pub async fn open(&self, unopened: Unopened) -> Result<OpenedKeys, DataKeyError> {
        let provider = self.provider.as_ref();
        open_data_keys(self.db.as_ref(), &self.encryption, provider, unopened).await
    }

    /// Wait until another server put a key on record while this one's was in
    /// doubt. Without a doubt, for ever.
    async fn decided_elsewhere(&self) {
        loop {
            tokio::time::sleep(DOUBT_INTERVAL).await;
            if !crate::saves::is_in_doubt(&self.encryption) {
                continue;
            }
            match crate::saves::refresh(self.db.as_ref(), &self.encryption).await {
                Ok(()) if crate::saves::is_in_doubt(&self.encryption) => {}
                Ok(()) => return,
                Err(source) => {
                    warn!(error = %source, "Could not look whether the encryption key was decided on");
                }
            }
        }
    }

    /// Look now whether another server put a key on record, for a request that
    /// can store a secret. One small query, and none once a key is on record.
    pub async fn look_for_decision(&self) -> Result<(), DbErr> {
        crate::saves::refresh(self.db.as_ref(), &self.encryption).await
    }

    /// Keep opening keys other processes add, until the task is dropped with
    /// its runtime. One small query a minute.
    pub async fn keep_open(self) {
        let mut reported = None;
        let mut interval = tokio::time::interval(REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                () = self.decided_elsewhere() => {}
            }
            match stored(self.db.as_ref(), self.provider.key_ref()).await {
                Ok(Some(stored)) => {
                    let (result, failures) =
                        open_missing(self.provider.as_ref(), &self.encryption, &stored).await;
                    // Said once, not every minute.
                    if reported.as_ref() != Some(&result) {
                        report(&failures);
                        info!(
                            opened = result.opened,
                            unopened = result.unopened.len(),
                            "Data keys loaded"
                        );
                        reported = Some(result);
                    }
                }
                Ok(None) => {}
                // The keys already open stay in use.
                Err(source) => warn!(error = %source, "Could not refresh the data keys"),
            }
        }
    }
}

/// Open the stored keys once, for a command that runs and exits.
pub async fn open_data_keys(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    provider: &dyn KeyProvider,
    unopened: Unopened,
) -> Result<OpenedKeys, DataKeyError> {
    let Some(stored) = stored(db, provider.key_ref()).await? else {
        match refuse_unasked_move(db, provider).await {
            // A restored backup can be from before data keys.
            Err(error @ DataKeyError::NotMoved { .. }) if unopened == Unopened::Report => {
                report(&[error]);
            }
            answer => answer?,
        }
        return Ok(OpenedKeys::default());
    };
    let (result, mut failures) = open_missing(provider, encryption, &stored).await;
    failures.extend(check_installation_key(db, encryption, provider).await?);
    if unopened == Unopened::Refuse && !failures.is_empty() {
        // One that waiting does not solve is the one to report.
        let permanent = failures
            .iter()
            .position(|failure| !is_temporary(failure))
            .unwrap_or(0);
        return Err(failures.swap_remove(permanent));
    }
    if unopened == Unopened::Report {
        crate::saves::start_in_spite_of_the_record(db, encryption)
            .await
            .map_err(database("reading"))?;
    }
    report(&failures);
    Ok(result)
}

/// The failure when this process has another installation's key file. A named
/// provider opens the data keys without it, but not the values it sealed.
///
/// The keys are wrapped by the installation key too, which says which one it
/// was. Without such a wrap nothing needs the file any more.
async fn check_installation_key(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    provider: &dyn KeyProvider,
) -> Result<Option<DataKeyError>, DataKeyError> {
    let own = encryption.local_key_provider().key_ref().clone();
    if &own == provider.key_ref() {
        // Opening the keys was the check.
        return Ok(None);
    }
    let known: Vec<String> = encryption_data_key_wraps::Entity::find()
        .select_only()
        .column(encryption_data_key_wraps::Column::KeyRef)
        .distinct()
        .filter(encryption_data_key_wraps::Column::KeyRef.starts_with("local:"))
        .into_tuple()
        .all(db)
        .await
        .map_err(database("reading the wraps of"))?;
    Ok(
        (!known.is_empty() && !known.iter().any(|key_ref| key_ref == own.as_str()))
            .then_some(DataKeyError::OtherInstallationKey { key_ref: own }),
    )
}

fn is_temporary(failure: &DataKeyError) -> bool {
    failure
        .provider_error()
        .is_some_and(KeyProviderError::is_temporary)
}

/// Whether `provider` wraps and unwraps a key right now. Nothing is stored.
pub async fn probe(provider: &dyn KeyProvider) -> Result<(), DataKeyError> {
    let purpose = KeyPurpose::Derivation;
    let create = |source| DataKeyError::Create {
        purpose: "probe",
        source,
    };
    let key = DataKey::generate().map_err(create)?;
    let id = KeyId::generate().map_err(create)?;
    let installation = InstallationId::parse("probe").ok_or(DataKeyError::NoInstallationId)?;
    wrap(provider, &key, &KeyBinding::new(installation, id, purpose))
        .await
        .map(|_| ())
}

fn report(failures: &[DataKeyError]) {
    for failure in failures {
        error!(
            error = %failure,
            "A data key is not open, so values it encrypted cannot be read here"
        );
    }
}

/// An installation somebody already uses, without stored keys, comes from a
/// release before data keys. A provider named there protects nothing: that is a
/// move, which an administrator asks for. Checked before the migrations as
/// well, so that a start that refuses changed nothing.
async fn refuse_unasked_move(
    db: &DatabaseConnection,
    provider: &dyn KeyProvider,
) -> Result<(), DataKeyError> {
    if provider.key_ref().is_local() || !is_in_use(db).await.map_err(database("looking for"))? {
        return Ok(());
    }
    Err(DataKeyError::NotMoved {
        key_ref: provider.key_ref().clone(),
    })
}

/// Whether the installation has a user. Its migrations add none, so a first
/// start that failed half way is still a first start.
async fn is_in_use(db: &DatabaseConnection) -> Result<bool, DbErr> {
    for query in [
        "SELECT to_regclass('users') IS NOT NULL AS found",
        "SELECT EXISTS (SELECT 1 FROM users) AS found",
    ] {
        let row = db
            .query_one(Statement::from_string(DatabaseBackend::Postgres, query))
            .await?;
        if !row.map_or(Ok(false), |row| row.try_get("", "found"))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the tables exist: a separate proxy can be newer than the control
/// plane that migrates its database.
async fn is_migrated(db: &DatabaseConnection) -> Result<bool, DbErr> {
    let row = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT to_regclass('encryption_data_key_wraps') IS NOT NULL AS migrated",
        ))
        .await?;
    row.map_or(Ok(false), |row| row.try_get("", "migrated"))
}

async fn installation_id(db: &DatabaseConnection) -> Result<InstallationId, DataKeyError> {
    encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .one(db)
        .await
        .map_err(database("reading"))?
        .and_then(|row| InstallationId::parse(&row.installation_id))
        .ok_or(DataKeyError::NoInstallationId)
}

/// The stored keys, or `None` when there are none.
async fn stored(
    db: &DatabaseConnection,
    key_ref: &KeyRef,
) -> Result<Option<StoredKeys>, DataKeyError> {
    if !is_migrated(db).await.map_err(database("looking for"))? {
        return Ok(None);
    }
    let keys = encryption_data_keys::Entity::find()
        .order_by_asc(encryption_data_keys::Column::Id)
        .all(db)
        .await
        .map_err(database("reading"))?;
    if keys.is_empty() {
        return Ok(None);
    }
    let mut wraps: HashMap<String, String> = encryption_data_key_wraps::Entity::find()
        .filter(encryption_data_key_wraps::Column::KeyRef.eq(key_ref.as_str()))
        .all(db)
        .await
        .map_err(database("reading"))?
        .into_iter()
        .map(|wrap| (wrap.data_key_id, wrap.wrapped_key))
        .collect();
    Ok(Some(StoredKeys {
        installation: installation_id(db).await?,
        keys: keys
            .into_iter()
            .map(|key| StoredKey {
                wrapped: wraps.remove(&key.id).map(WrappedKey::new),
                id: key.id,
                purpose: key.purpose,
                check_value: key.check_value,
            })
            .collect(),
    }))
}

/// Wrap `key` and open the result again: nothing is stored that the provider
/// does not give back.
async fn wrap(
    provider: &dyn KeyProvider,
    key: &DataKey,
    binding: &KeyBinding,
) -> Result<WrappedKey, DataKeyError> {
    let failed = |source| DataKeyError::Wrap {
        key_id: binding.key_id().clone(),
        purpose: binding.purpose().as_str(),
        key_ref: provider.key_ref().clone(),
        source: Box::new(source),
    };
    let wrapped = in_time(provider, provider.wrap(key, binding))
        .await
        .map_err(failed)?;
    let opened = in_time(provider, provider.unwrap(&wrapped, binding))
        .await
        .map_err(failed)?;
    if !opened.is_same_as(key) {
        return Err(different_key(provider, binding));
    }
    Ok(wrapped)
}

async fn unwrap(
    provider: &dyn KeyProvider,
    wrapped: &WrappedKey,
    check_value: &str,
    binding: &KeyBinding,
) -> Result<DataKey, DataKeyError> {
    let key = in_time(provider, provider.unwrap(wrapped, binding))
        .await
        .map_err(|source| DataKeyError::Unwrap {
            key_id: binding.key_id().clone(),
            purpose: binding.purpose().as_str(),
            key_ref: provider.key_ref().clone(),
            source: Box::new(source),
        })?;
    if !key.matches_check_value(binding.key_id(), check_value) {
        return Err(different_key(provider, binding));
    }
    Ok(key)
}

fn different_key(provider: &dyn KeyProvider, binding: &KeyBinding) -> DataKeyError {
    DataKeyError::DifferentKey {
        key_id: binding.key_id().clone(),
        purpose: binding.purpose().as_str(),
        key_ref: provider.key_ref().clone(),
    }
}

/// `call`, or [`KeyProviderError::Unavailable`] when it takes too long.
async fn in_time<T>(
    provider: &dyn KeyProvider,
    call: impl Future<Output = Result<T, KeyProviderError>>,
) -> Result<T, KeyProviderError> {
    match tokio::time::timeout(PROVIDER_TIMEOUT, call).await {
        Ok(answer) => answer,
        Err(_) => Err(KeyProviderError::Unavailable {
            provider: provider.key_ref().provider().to_string(),
            reason: format!("no answer within {} seconds", PROVIDER_TIMEOUT.as_secs()),
        }),
    }
}

/// Unwrap the stored keys that are not open yet. The open ones stay.
async fn open_missing(
    provider: &dyn KeyProvider,
    encryption: &EncryptionService,
    stored: &StoredKeys,
) -> (OpenedKeys, Vec<DataKeyError>) {
    let mut ring = encryption.data_keys().as_ref().clone();
    let mut result = OpenedKeys::default();
    let mut failures = Vec::new();
    let mut added = false;
    // An unavailable provider is not asked again for the next key: each call
    // could take as long as the first.
    let mut unavailable = false;
    for key in &stored.keys {
        let (Some(id), Some(purpose)) = (KeyId::parse(&key.id), KeyPurpose::parse(&key.purpose))
        else {
            warn!(
                key_id = %key.id,
                purpose = %key.purpose,
                "A data key was added by a newer release and is not used here"
            );
            result.unopened.push(key.id.clone());
            continue;
        };
        if ring.contains(&id) {
            result.opened += 1;
            continue;
        }
        let opened = match &key.wrapped {
            Some(_) if unavailable => {
                result.unopened.push(key.id.clone());
                continue;
            }
            Some(wrapped) => {
                let binding = KeyBinding::new(stored.installation.clone(), id.clone(), purpose);
                unwrap(provider, wrapped, &key.check_value, &binding).await
            }
            None => Err(DataKeyError::NotProtected {
                key_id: id.clone(),
                purpose: purpose.as_str(),
                key_ref: provider.key_ref().clone(),
            }),
        };
        match opened {
            Ok(opened) => {
                ring.insert(id, purpose, opened);
                added = true;
                result.opened += 1;
            }
            Err(failure) => {
                unavailable |= is_temporary(&failure);
                failures.push(failure);
                result.unopened.push(key.id.clone());
            }
        }
    }
    if added {
        encryption.install_data_keys(ring);
    }
    (result, failures)
}

#[cfg(test)]
mod tests;
