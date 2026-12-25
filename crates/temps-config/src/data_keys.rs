// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Opens the data keys stored in the database, so a process can read values
//! that name one (`temps_core::data_keys`).
//!
//! Called once when a process has its database connection and before it reads
//! an encrypted value, then on an interval, so a key added by another process
//! opens here without a restart. No request waits for it.
//!
//! A key that does not open never stops a process: values it sealed fail one
//! by one with an error that names it, as a value sealed with a foreign key
//! always has, and everything else keeps working.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, Set, Statement, TransactionTrait,
};
use temps_core::data_keys::{
    KeyId, KeyProvider, KeyProviderError, KeyPurpose, KeyRing, WrappedKey,
};
use temps_core::{EncryptionError, EncryptionService};
use temps_entities::{encryption_data_key_wraps, encryption_data_keys};
use tracing::{error, info, warn};

/// How soon a process opens a key another one added.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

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

    #[error(transparent)]
    Provider(#[from] KeyProviderError),
}

fn database(operation: &'static str) -> impl Fn(DbErr) -> DataKeyError {
    move |source| DataKeyError::Database { operation, source }
}

/// A stored key, with what the provider's key sealed of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredKey {
    id: String,
    purpose: String,
    wrapped: Option<WrappedKey>,
}

/// What a process could open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenedKeys {
    pub opened: usize,
    /// Ids of keys that are stored and did not open here.
    pub unopened: Vec<String>,
}

/// Opens the stored data keys into one [`EncryptionService`].
pub struct DataKeys {
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    provider: Arc<dyn KeyProvider>,
}

impl DataKeys {
    /// Keys protected by the installation key `encryption` runs with.
    pub fn new(db: Arc<DatabaseConnection>, encryption: Arc<EncryptionService>) -> Self {
        let provider = Arc::new(encryption.local_key_provider());
        Self::with_provider(db, encryption, provider)
    }

    pub fn with_provider(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        provider: Arc<dyn KeyProvider>,
    ) -> Self {
        Self {
            db,
            encryption,
            provider,
        }
    }

    /// Store the installation key as the derivation key, unless one is stored.
    /// Values Temps derives then survive a new installation key. Only the
    /// control plane does this, after its migrations.
    pub async fn ensure_derivation_key(&self) -> Result<(), DataKeyError> {
        let purpose = KeyPurpose::Derivation;
        let exists = encryption_data_keys::Entity::find()
            .filter(encryption_data_keys::Column::Purpose.eq(purpose.as_str()))
            .one(self.db.as_ref())
            .await
            .map_err(database("reading"))?
            .is_some();
        if exists {
            return Ok(());
        }
        let id = KeyId::generate().map_err(|source| DataKeyError::Create {
            purpose: purpose.as_str(),
            source,
        })?;
        let wrapped = self
            .provider
            .wrap(&id, purpose, &self.encryption.original_derivation_key())
            .await?;
        let created_at = chrono::Utc::now();
        let transaction = self.db.begin().await.map_err(database("storing"))?;
        // Two control planes starting together both get here: the unique index
        // keeps the first key, and the other adds nothing.
        let stored = encryption_data_keys::Entity::insert(encryption_data_keys::ActiveModel {
            id: Set(id.to_string()),
            purpose: Set(purpose.as_str().to_string()),
            created_at: Set(created_at),
        })
        .on_conflict(OnConflict::new().do_nothing().to_owned())
        .exec_without_returning(&transaction)
        .await
        .map_err(database("storing"))?;
        if stored > 0 {
            encryption_data_key_wraps::Entity::insert(encryption_data_key_wraps::ActiveModel {
                data_key_id: Set(id.to_string()),
                key_ref: Set(self.provider.key_ref().to_string()),
                wrapped_key: Set(wrapped.as_str().to_string()),
                created_at: Set(created_at),
            })
            .exec_without_returning(&transaction)
            .await
            .map_err(database("storing"))?;
        }
        transaction.commit().await.map_err(database("storing"))
    }

    /// Open every stored key and hand the ones that opened to the encryption
    /// service.
    pub async fn open(&self) -> Result<OpenedKeys, DataKeyError> {
        let stored = self.stored().await?;
        Ok(install(self.provider.as_ref(), &self.encryption, &stored).await)
    }

    /// Keep opening keys other processes add, until the task is dropped with
    /// its runtime. One small query a minute.
    pub async fn keep_open(self) {
        let mut installed = None;
        let mut interval = tokio::time::interval(REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match self.stored().await {
                Ok(stored) if installed.as_ref() != Some(&stored) => {
                    let result = install(self.provider.as_ref(), &self.encryption, &stored).await;
                    info!(
                        opened = result.opened,
                        unopened = result.unopened.len(),
                        "Data keys loaded"
                    );
                    installed = Some(stored);
                }
                Ok(_) => {}
                // The keys already open stay in use.
                Err(source) => warn!(error = %source, "Could not refresh the data keys"),
            }
        }
    }

    async fn stored(&self) -> Result<Vec<StoredKey>, DataKeyError> {
        stored(self.db.as_ref(), self.provider.as_ref()).await
    }
}

/// Open the stored keys once, for a command that runs and exits.
pub async fn open_data_keys(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<OpenedKeys, DataKeyError> {
    let provider = encryption.local_key_provider();
    let stored = stored(db, &provider).await?;
    Ok(install(&provider, encryption, &stored).await)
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

async fn stored(
    db: &DatabaseConnection,
    provider: &dyn KeyProvider,
) -> Result<Vec<StoredKey>, DataKeyError> {
    if !is_migrated(db).await.map_err(database("looking for"))? {
        return Ok(Vec::new());
    }
    let keys = encryption_data_keys::Entity::find()
        .order_by_asc(encryption_data_keys::Column::Id)
        .all(db)
        .await
        .map_err(database("reading"))?;
    let mut wraps: std::collections::HashMap<String, String> =
        encryption_data_key_wraps::Entity::find()
            .filter(encryption_data_key_wraps::Column::KeyRef.eq(provider.key_ref().as_str()))
            .all(db)
            .await
            .map_err(database("reading"))?
            .into_iter()
            .map(|wrap| (wrap.data_key_id, wrap.wrapped_key))
            .collect();
    Ok(keys
        .into_iter()
        .map(|key| StoredKey {
            wrapped: wraps.remove(&key.id).map(WrappedKey::new),
            id: key.id,
            purpose: key.purpose,
        })
        .collect())
}

async fn install(
    provider: &dyn KeyProvider,
    encryption: &EncryptionService,
    stored: &[StoredKey],
) -> OpenedKeys {
    let mut ring = KeyRing::default();
    let mut result = OpenedKeys::default();
    for key in stored {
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
        let opened = match &key.wrapped {
            Some(wrapped) => provider.unwrap(&id, purpose, wrapped).await,
            None => {
                warn!(
                    key_id = %id,
                    purpose = purpose.as_str(),
                    key_ref = %provider.key_ref(),
                    "A data key is not protected by the installation key this process runs \
                     with, so values it encrypted cannot be read here"
                );
                result.unopened.push(key.id.clone());
                continue;
            }
        };
        match opened {
            Ok(opened) => {
                ring.insert(id, purpose, opened);
                result.opened += 1;
            }
            Err(source) => {
                error!(
                    key_id = %id,
                    error = %source,
                    "A data key could not be opened, so values it encrypted cannot be read here"
                );
                result.unopened.push(key.id.clone());
            }
        }
    }
    encryption.install_data_keys(ring);
    result
}

#[cfg(test)]
mod tests;
