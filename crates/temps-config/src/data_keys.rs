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

pub mod backup;
pub mod guard;
pub mod keep;
pub mod start;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::installation_key_check::{judge, KeyEvidence, Unclear};
use crate::installation_key_doubt;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, FromQueryResult, QueryFilter, QuerySelect, Set, Statement, TransactionTrait,
};
use temps_core::data_keys::{DataKey, KeyId, KeyPurpose};
use temps_core::key_provider::{
    InstallationId, KeyBinding, KeyProvider, KeyProviderError, KeyRef, WrappedKey,
};
use temps_core::{EncryptionError, EncryptionService};
use temps_entities::{encryption_data_key_wraps, encryption_data_keys, encryption_installation};
use tracing::{debug, error, info, warn};

/// How soon a process opens a key another one added.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// How long it waits when a value named a key it has not opened.
const REFRESH_WHEN_MISSING: Duration = Duration::from_secs(5);

/// How soon a server whose key is in doubt notices what was decided on another
/// one, where no request makes it look.
const DOUBT_INTERVAL: Duration = Duration::from_secs(5);

/// How long after a sealing key is stored the first value is sealed with it:
/// several refreshes of a slow process.
pub const SEALING_DELAY: Duration = Duration::from_secs(600);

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
         keys cannot be opened. Restore its row from a backup"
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
         with. If its row in encryption_data_key_wraps was deleted, restore it from a backup"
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
        "this server's encryption key ({key_ref}) is not recorded as this installation's own, \
         because it was not seen to open a stored secret. Put the original encryption_key file \
         back and restart Temps; its log says at the start whether the key opens them"
    )]
    InstallationKeyNotRecorded { key_ref: KeyRef },

    #[error(
        "this server's encryption key ({key_ref}) is not the one this installation uses, so \
         stored values encrypted with that one cannot be read"
    )]
    OtherInstallationKey { key_ref: KeyRef },

    #[error(
        "nothing was saved: the keys this server encrypts secrets with are no longer in its \
         database. It was restored to an earlier time, or replaced, while Temps was running. \
         Finish the restore, then restart Temps"
    )]
    KeysGone,

    #[error(
        "nothing was saved: a key this server encrypts secrets with, or its wrapped form, was \
         deleted or changed in the database. Restore the rows of encryption_installation, \
         encryption_data_keys and encryption_data_key_wraps from a backup. Do not restart Temps \
         before that: it still has the keys, and goes on by itself when the rows are back"
    )]
    KeysDamaged,

    #[error(
        "this installation encrypts with data keys, and none is active for {purpose}: a row of \
         encryption_data_keys was removed or its active_from was cleared. Restore it from a \
         backup; nothing goes back to the installation key"
    )]
    NoActiveKey { purpose: &'static str },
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
            | Self::InstallationKeyNotRecorded { .. }
            | Self::OtherInstallationKey { .. }
            | Self::KeysGone
            | Self::KeysDamaged
            | Self::NoActiveKey { .. } => None,
        }
    }

    /// Whether a stored data key does not open with the key this process runs
    /// with.
    pub fn is_unopened_key(&self) -> bool {
        match self {
            Self::Unwrap { .. }
            | Self::DifferentKey { .. }
            | Self::NotProtected { .. }
            | Self::OtherInstallationKey { .. }
            | Self::NoActiveKey { .. } => true,
            Self::Database { .. }
            | Self::Create { .. }
            | Self::NoInstallationId
            | Self::NotMoved { .. }
            | Self::InstallationKeyNotRecorded { .. }
            | Self::KeysGone
            | Self::KeysDamaged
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
    /// Every new value is sealed with a data key.
    sealing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredKey {
    id: String,
    purpose: String,
    check_value: String,
    /// Seals new values. The last one of a purpose does, when there are more.
    active: bool,
    wrapped: Option<WrappedKey>,
}

#[derive(FromQueryResult)]
struct KeyRow {
    id: String,
    purpose: String,
    check_value: String,
    active: bool,
}

/// What a process has open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenedKeys {
    pub opened: usize,
    /// Ids of keys that are stored and did not open here, and the purposes no key
    /// is active for although one has to be.
    pub unopened: Vec<String>,
}

/// Opens the stored data keys into one [`EncryptionService`].
pub struct DataKeys {
    pub(crate) db: Arc<DatabaseConnection>,
    pub(crate) encryption: Arc<EncryptionService>,
    provider: Arc<dyn KeyProvider>,
    opened: guard::OpenedWraps,
    /// Why the key of this process was in doubt at its start. The noted doubt can
    /// be about another server's key.
    unclear: OnceLock<Unclear>,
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
            opened: guard::OpenedWraps::default(),
            unclear: OnceLock::new(),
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
    /// An installation that has no encrypted value yet uses data keys from the
    /// start. Any other goes on with the installation key until an
    /// administrator says otherwise ([`Self::start_sealing`]), because the
    /// releases before data keys cannot read what they seal.
    pub async fn ensure_derivation_key(&self) -> Result<(), DataKeyError> {
        let opens_none_entered = self.record_right_key().await?;
        crate::saves::settle(self.db.as_ref(), &self.encryption, opens_none_entered)
            .await
            .map_err(database("finding out what may be encrypted before storing"))
    }

    /// Returns whether people entered secrets that are in doubt, and the key opens
    /// none of them.
    async fn record_right_key(&self) -> Result<bool, DataKeyError> {
        if self.is_recorded(self.db.as_ref()).await? {
            return Ok(false);
        }
        // Every database has the row from its migrations on. Without it, the rows of
        // the keys can be gone too, and nothing would say that they were there.
        installation_id(self.db.as_ref()).await?;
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
        let is_new = !crate::reencryption::holds_encrypted_values(self.db.as_ref())
            .await
            .map_err(database("looking for values sealed without"))?;
        let mut keys = vec![self.first_key().await?];
        if is_new {
            guard::guard_every_table(self.db.as_ref()).await?;
            keys.extend(self.new_sealing_keys(Duration::ZERO).await?);
        }
        let transaction = self.db.begin().await.map_err(database("storing"))?;
        // In the order of `keep_key`, or the two could wait for each other.
        installation_key_doubt::lock(&transaction)
            .await
            .map_err(database("storing"))?;
        store_first(&transaction, keys).await?;
        transaction.commit().await.map_err(database("storing"))?;
        if is_new {
            self.open(Unopened::Refuse).await?;
        }
        Ok(false)
    }

    /// The installation key, wrapped to be the first derivation key.
    async fn first_key(&self) -> Result<NewKey, DataKeyError> {
        let key = self.encryption.original_derivation_key();
        self.new_key(KeyPurpose::Derivation, key, None).await
    }

    /// Seal new values with data keys from `delay` on, unless this installation
    /// already does; whether that is new.
    ///
    /// `delay` gives every running process the time to open the keys before the
    /// first value names one: [`SEALING_DELAY`].
    ///
    /// Refused unless the installation key of this process and its provider open
    /// the stored derivation key: with the wrong key file in place the new keys
    /// would be wrapped with the wrong key.
    pub async fn start_sealing(&self, delay: Duration) -> Result<bool, DataKeyError> {
        let started: Option<()> = self
            .start_sealing_and(delay, |_, _| Box::pin(async { Ok::<_, DataKeyError>(()) }))
            .await?;
        Ok(started.is_some())
    }

    /// [`Self::start_sealing`], with what `record` writes in the same transaction:
    /// it gets the moment from which on data keys seal, and both are stored or
    /// neither is. `None` when the installation had started already.
    pub(crate) async fn start_sealing_and<T, E, R>(
        &self,
        delay: Duration,
        record: R,
    ) -> Result<Option<T>, E>
    where
        E: From<DataKeyError>,
        R: for<'t> FnOnce(
            temps_core::DBDateTime,
            &'t DatabaseTransaction,
        ) -> futures::future::BoxFuture<'t, Result<T, E>>,
    {
        if let Some(refused) = self.missing() {
            return Err(refused.into());
        }
        if self.sealing_from().await?.is_some() {
            return Ok(None);
        }
        self.require_own_keys(self.db.as_ref()).await?;
        guard::guard_every_table(self.db.as_ref()).await?;
        let keys = self.new_sealing_keys(delay).await?;
        let transaction = self.db.begin().await.map_err(database("storing"))?;
        lock_installation(&transaction).await?;
        if sealing_from(&transaction).await?.is_some() {
            transaction.rollback().await.map_err(database("reading"))?;
            return Ok(None);
        }
        // Again, on what is stored now.
        self.require_installation_key(&transaction).await?;
        insert(&transaction, keys).await?;
        let from = sealing_from(&transaction)
            .await?
            .ok_or(DataKeyError::NoInstallationId)?;
        let recorded = record(from, &transaction).await?;
        transaction.commit().await.map_err(database("storing"))?;
        Ok(Some(recorded))
    }

    /// Refuse unless this process has the keys of this installation: its
    /// installation key and, when it is another one, its provider's.
    pub(crate) async fn require_own_keys(
        &self,
        db: &impl ConnectionTrait,
    ) -> Result<(), DataKeyError> {
        self.require_installation_key(db).await?;
        if !self.provider.key_ref().is_local() {
            opens_derivation_key(db, self.provider.as_ref()).await?;
        }
        Ok(())
    }

    /// Refuse unless the installation key opens the stored derivation key. That
    /// one is stored says nothing: with the wrong key file, somebody can start the
    /// server all the same ([`Unopened::Report`]).
    async fn require_installation_key(
        &self,
        db: &impl ConnectionTrait,
    ) -> Result<(), DataKeyError> {
        let local = self.encryption.local_key_provider();
        if !self.is_recorded(db).await? {
            return Err(DataKeyError::InstallationKeyNotRecorded {
                key_ref: local.key_ref().clone(),
            });
        }
        match opens_derivation_key(db, &local).await {
            Err(error) if error.is_unopened_key() => Err(DataKeyError::OtherInstallationKey {
                key_ref: local.key_ref().clone(),
            }),
            answer => answer,
        }
    }

    /// Whether an installation key is stored as the derivation key.
    async fn is_recorded(&self, db: &impl ConnectionTrait) -> Result<bool, DataKeyError> {
        Ok(derivation_key(db).await?.is_some())
    }

    async fn new_sealing_keys(&self, delay: Duration) -> Result<Vec<NewKey>, DataKeyError> {
        let mut keys = Vec::new();
        for purpose in KeyPurpose::ALL {
            if purpose == KeyPurpose::Derivation {
                continue;
            }
            let key = DataKey::generate().map_err(|source| DataKeyError::Create {
                purpose: purpose.as_str(),
                source,
            })?;
            keys.push(self.new_key(purpose, key, Some(delay)).await?);
        }
        Ok(keys)
    }

    /// `key`, wrapped with the installation key, and with the named provider's
    /// as well when there is one: an installation goes back to its key file by
    /// removing the key provider file, until an administrator removes that way
    /// back.
    async fn new_key(
        &self,
        purpose: KeyPurpose,
        key: DataKey,
        active_in: Option<Duration>,
    ) -> Result<NewKey, DataKeyError> {
        let id = KeyId::generate().map_err(|source| DataKeyError::Create {
            purpose: purpose.as_str(),
            source,
        })?;
        let installation = installation_id(self.db.as_ref()).await?;
        let binding = KeyBinding::new(installation, id.clone(), purpose);
        let local = self.encryption.local_key_provider();
        let mut wraps = vec![(local.key_ref().clone(), wrap(&local, &key, &binding).await?)];
        if self.provider.key_ref() != local.key_ref() {
            let provider = self.provider.as_ref();
            let wrapped = wrap(provider, &key, &binding).await?;
            wraps.push((provider.key_ref().clone(), wrapped));
        }
        Ok(NewKey {
            check_value: key.check_value(&id),
            id,
            purpose,
            active_in,
            wraps,
        })
    }

    /// The provider key that protects the data keys of this process.
    pub fn key_ref(&self) -> &KeyRef {
        self.provider.key_ref()
    }

    /// Whether data keys seal new values now, by the database's clock or because they
    /// did before.
    pub async fn is_sealing(&self) -> Result<bool, DataKeyError> {
        let row = self
            .db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!("SELECT {SEALING} AS sealing FROM encryption_installation i WHERE id = $1"),
                [encryption_installation::ROW_ID.into()],
            ))
            .await
            .map_err(database("reading"))?;
        row.map_or(Ok(false), |row| row.try_get("", "sealing"))
            .map_err(database("reading"))
    }

    /// From when on new values are sealed with data keys; `None` while the
    /// installation key seals them.
    pub async fn sealing_from(&self) -> Result<Option<temps_core::DBDateTime>, DataKeyError> {
        sealing_from(self.db.as_ref()).await
    }

    /// Open every stored key that is not open yet and hand it to the encryption
    /// service.
    pub async fn open(&self, unopened: Unopened) -> Result<OpenedKeys, DataKeyError> {
        let provider = self.provider.as_ref();
        let db = self.db.as_ref();
        open_stored(db, &self.encryption, provider, unopened, &self.opened).await
    }

    /// Keep opening keys other processes add, and look whether the ones in use are
    /// still stored ([`guard`]), until the task is dropped with its runtime. One
    /// small query a minute, and one every few seconds.
    pub async fn keep_open(self: Arc<Self>) {
        tokio::join!(self.keep_opening(), self.keep_looking_for_keys());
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

    async fn keep_opening(&self) {
        let mut reported = None;
        let mut interval = tokio::time::interval(REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // A value that names a key this process has not opened does not wait
            // for the interval, but a value nobody can open does not make it ask
            // all the time either.
            tokio::select! {
                _ = interval.tick() => {}
                () = async {
                    self.encryption.data_key_missing().await;
                    tokio::time::sleep(REFRESH_WHEN_MISSING).await;
                } => {}
                () = self.decided_elsewhere() => {}
            }
            match stored(self.db.as_ref(), self.provider.key_ref()).await {
                Ok(Some(stored)) => {
                    let (result, failures) = open_missing(
                        self.provider.as_ref(),
                        &self.encryption,
                        &stored,
                        &self.opened,
                    )
                    .await;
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

/// A key ready to be stored.
struct NewKey {
    id: KeyId,
    purpose: KeyPurpose,
    check_value: String,
    active_in: Option<Duration>,
    wraps: Vec<(KeyRef, WrappedKey)>,
}

/// Wait for any other process that adds keys, until the transaction ends.
async fn lock_installation(transaction: &DatabaseTransaction) -> Result<(), DataKeyError> {
    encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .lock_exclusive()
        .one(transaction)
        .await
        .map_err(database("locking"))?
        .map(|_| ())
        .ok_or(DataKeyError::NoInstallationId)
}

/// The stored derivation key.
async fn derivation_key(
    db: &impl ConnectionTrait,
) -> Result<Option<encryption_data_keys::Model>, DataKeyError> {
    encryption_data_keys::Entity::find()
        .filter(encryption_data_keys::Column::Purpose.eq(KeyPurpose::Derivation.as_str()))
        .one(db)
        .await
        .map_err(database("reading"))
}

/// Fails unless `provider` opens the stored derivation key.
async fn opens_derivation_key(
    db: &impl ConnectionTrait,
    provider: &dyn KeyProvider,
) -> Result<(), DataKeyError> {
    let Some(key) = derivation_key(db).await? else {
        return Err(DataKeyError::NoActiveKey {
            purpose: KeyPurpose::Derivation.as_str(),
        });
    };
    let id = KeyId::parse(&key.id).ok_or(DataKeyError::NoInstallationId)?;
    let wrap = encryption_data_key_wraps::Entity::find_by_id((
        key.id.clone(),
        provider.key_ref().to_string(),
    ))
    .one(db)
    .await
    .map_err(database("reading the wraps of"))?
    .ok_or_else(|| DataKeyError::NotProtected {
        key_id: id.clone(),
        purpose: KeyPurpose::Derivation.as_str(),
        key_ref: provider.key_ref().clone(),
    })?;
    let binding = KeyBinding::new(installation_id(db).await?, id, KeyPurpose::Derivation);
    let wrapped = WrappedKey::new(wrap.wrapped_key);
    unwrap(provider, &wrapped, &key.check_value, &binding)
        .await
        .map(|_| ())
}

/// Whether data keys seal new values, for the row `i` of `encryption_installation`.
/// Read before the migrations run, so a column may not exist yet.
///
/// A stored key that seals values is enough to say so when the times are gone:
/// they are only ever stored together, so somebody has cleared them. No key is
/// active then, and the server says what is missing instead of going back to the
/// installation key.
const SEALING: &str = "(COALESCE((to_jsonb(i) ->> 'sealing_from')::timestamptz <= now(), false) \
     OR to_jsonb(i) ->> 'sealing_began_at' IS NOT NULL \
     OR (to_jsonb(i) ->> 'sealing_from' IS NULL \
         AND EXISTS (SELECT 1 FROM encryption_data_keys s WHERE s.purpose <> 'derivation')))";

/// From when on this installation seals with data keys. Kept apart from the
/// keys, so that losing one does not look like not having started; and a key that
/// is there says that it has, when the time is gone.
async fn sealing_from(
    db: &impl ConnectionTrait,
) -> Result<Option<temps_core::DBDateTime>, DataKeyError> {
    db.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT COALESCE(i.sealing_from, i.sealing_began_at, \
                         (SELECT min(k.created_at) FROM encryption_data_keys k \
                          WHERE k.purpose <> 'derivation')) AS sealing_from \
         FROM encryption_installation i WHERE i.id = $1",
        [encryption_installation::ROW_ID.into()],
    ))
    .await
    .map_err(database("reading"))?
    .ok_or(DataKeyError::NoInstallationId)?
    .try_get("", "sealing_from")
    .map_err(database("reading"))
}

/// Store the first keys of an installation and end the doubt; `false` when there
/// are some already. Two control planes starting together both get here: the first
/// to lock the row stores its keys, and the other finds them.
async fn store_first(
    transaction: &DatabaseTransaction,
    keys: Vec<NewKey>,
) -> Result<bool, DataKeyError> {
    lock_installation(transaction).await?;
    if derivation_key(transaction).await?.is_some() {
        return Ok(false);
    }
    insert(transaction, keys).await?;
    installation_key_doubt::clear(transaction)
        .await
        .map_err(database("storing"))?;
    Ok(true)
}

async fn insert(transaction: &DatabaseTransaction, keys: Vec<NewKey>) -> Result<(), DataKeyError> {
    if let Some(delay) = keys.iter().filter_map(|key| key.active_in).max() {
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "UPDATE encryption_installation \
                 SET sealing_from = now() + make_interval(secs => $2) WHERE id = $1",
                [
                    encryption_installation::ROW_ID.into(),
                    delay.as_secs_f64().into(),
                ],
            ))
            .await
            .map_err(database("storing"))?;
    }
    for key in keys {
        // The database's clock, which also decides when the key is active.
        transaction
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO encryption_data_keys (id, purpose, check_value, active_from) \
                 VALUES ($1, $2, $3, now() + make_interval(secs => $4))",
                [
                    key.id.as_str().into(),
                    key.purpose.as_str().into(),
                    key.check_value.into(),
                    key.active_in.map(|delay| delay.as_secs_f64()).into(),
                ],
            ))
            .await
            .map_err(database("storing"))?;
        encryption_data_key_wraps::Entity::insert_many(key.wraps.into_iter().map(
            |(key_ref, wrapped)| encryption_data_key_wraps::ActiveModel {
                data_key_id: Set(key.id.to_string()),
                key_ref: Set(key_ref.to_string()),
                wrapped_key: Set(wrapped.as_str().to_string()),
                created_at: Set(chrono::Utc::now()),
            },
        ))
        .exec_without_returning(transaction)
        .await
        .map_err(database("storing"))?;
    }
    Ok(())
}

/// Open the stored keys once, for a command that runs and exits.
pub async fn open_data_keys(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    provider: &dyn KeyProvider,
    unopened: Unopened,
) -> Result<OpenedKeys, DataKeyError> {
    let opened = guard::OpenedWraps::default();
    open_stored(db, encryption, provider, unopened, &opened).await
}

/// [`open_data_keys`], and note in `wraps` what was opened.
async fn open_stored(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    provider: &dyn KeyProvider,
    unopened: Unopened,
    wraps: &guard::OpenedWraps,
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
    let (result, mut failures) = open_missing(provider, encryption, &stored, wraps).await;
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
/// The derivation key is wrapped by the installation key too, which says which
/// one it was. Without such a wrap nothing needs the file any more.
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
    let Some(derivation) = derivation_key(db).await? else {
        return Ok(None);
    };
    let known: Vec<String> = encryption_data_key_wraps::Entity::find()
        .select_only()
        .column(encryption_data_key_wraps::Column::KeyRef)
        .filter(encryption_data_key_wraps::Column::DataKeyId.eq(derivation.id))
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

/// Read before the migrations run, so only this column is there for sure.
async fn installation_id(db: &impl ConnectionTrait) -> Result<InstallationId, DataKeyError> {
    encryption_installation::Entity::find_by_id(encryption_installation::ROW_ID)
        .select_only()
        .column(encryption_installation::Column::InstallationId)
        .into_tuple::<String>()
        .one(db)
        .await
        .map_err(database("reading"))?
        .and_then(|id| InstallationId::parse(&id))
        .ok_or(DataKeyError::NoInstallationId)
}

/// Keep on record that data keys seal from now on, once their time has come. The
/// time itself decides nothing afterwards: a clock that is set back would else
/// make the next start seal with the installation key again.
///
/// A start that lies further ahead than it is ever put there says that the clock
/// was set back before sealing began. It is then put [`SEALING_DELAY`] ahead once
/// more, instead of waiting for the clock to catch up.
///
/// It can fail where the database is read-only, or not migrated yet. Whether data
/// keys seal is then up to the time, and the next look a minute later tries again.
async fn note_sealing_began(db: &DatabaseConnection) {
    let noted = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH late AS ( \
                 UPDATE encryption_data_keys k \
                 SET active_from = now() + make_interval(secs => $2) \
                 FROM encryption_installation i \
                 WHERE i.id = $1 AND i.sealing_began_at IS NULL \
                   AND i.sealing_from > now() + make_interval(secs => $2 + 60) \
                   AND k.active_from = i.sealing_from) \
             UPDATE encryption_installation \
             SET sealing_began_at = CASE WHEN sealing_from <= now() THEN now() END, \
                 sealing_from = CASE WHEN sealing_from <= now() THEN sealing_from \
                                     ELSE now() + make_interval(secs => $2) END \
             WHERE id = $1 AND sealing_began_at IS NULL \
               AND (sealing_from <= now() OR sealing_from > now() + make_interval(secs => $2 + 60))",
            [
                encryption_installation::ROW_ID.into(),
                SEALING_DELAY.as_secs_f64().into(),
            ],
        ))
        .await;
    if let Err(error) = noted {
        debug!(%error, "Could not note that data keys seal from now on");
    }
}

/// The stored keys, or `None` when there are none.
async fn stored(
    db: &DatabaseConnection,
    key_ref: &KeyRef,
) -> Result<Option<StoredKeys>, DataKeyError> {
    if !is_migrated(db).await.map_err(database("looking for"))? {
        return Ok(None);
    }
    note_sealing_began(db).await;
    // Read before the migrations run, so these columns may not exist yet. The
    // database's clock decides, for every process the same, until sealing has
    // begun: from then on the keys it began with are active whatever the clock
    // says.
    let keys = KeyRow::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT k.id, k.purpose, k.check_value, \
                COALESCE((to_jsonb(k) ->> 'active_from')::timestamptz <= now() \
                         OR (to_jsonb(i) ->> 'sealing_began_at' IS NOT NULL \
                             AND (to_jsonb(k) ->> 'active_from')::timestamptz \
                                 <= (to_jsonb(i) ->> 'sealing_from')::timestamptz), \
                         false) AS active \
         FROM encryption_data_keys k LEFT JOIN encryption_installation i ON i.id = $1 \
         ORDER BY (to_jsonb(k) ->> 'active_from')::timestamptz NULLS FIRST, k.id",
        [encryption_installation::ROW_ID.into()],
    ))
    .all(db)
    .await
    .map_err(database("reading"))?;
    let sealing = db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            format!("SELECT {SEALING} AS sealing FROM encryption_installation i WHERE id = $1"),
            [encryption_installation::ROW_ID.into()],
        ))
        .await
        .and_then(|row| row.map_or(Ok(false), |row| row.try_get("", "sealing")))
        .map_err(database("reading"))?;
    if keys.is_empty() && !sealing {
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
        sealing,
        keys: keys
            .into_iter()
            .map(|key| StoredKey {
                wrapped: wraps.remove(&key.id).map(WrappedKey::new),
                id: key.id,
                purpose: key.purpose,
                check_value: key.check_value,
                active: key.active,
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
    wraps: &guard::OpenedWraps,
) -> (OpenedKeys, Vec<DataKeyError>) {
    let mut ring = encryption.data_keys().as_ref().clone();
    let mut result = OpenedKeys::default();
    let mut failures = Vec::new();
    let mut added = false;
    let mut active = BTreeMap::new();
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
        if key.active {
            active.insert(purpose, id.clone());
        }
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
                let opened = unwrap(provider, wrapped, &key.check_value, &binding).await;
                if opened.is_ok() {
                    wraps.note(&id, &stored.installation, wrapped, &key.check_value);
                }
                opened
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
    for (purpose, id) in active {
        if ring.active(purpose) != Some(&id) {
            ring.activate(purpose, id);
            added = true;
        }
    }
    if stored.sealing {
        if !ring.requires_data_keys() {
            ring.require_data_keys();
            added = true;
        }
        for purpose in KeyPurpose::ALL {
            if purpose != KeyPurpose::Derivation && ring.active(purpose).is_none() {
                failures.push(DataKeyError::NoActiveKey {
                    purpose: purpose.as_str(),
                });
                result
                    .unopened
                    .push(format!("the active one for {}", purpose.as_str()));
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
