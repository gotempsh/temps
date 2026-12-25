// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The key providers this program has ([`crate::register_key_provider`]) and
//! which one an installation uses.

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use sea_orm::DatabaseConnection;
use temps_config::data_keys::DataKeys;
use temps_config::key_provider_file::{ChosenKeyProvider, KeyProviderFileError};
use temps_core::key_provider::{
    KeyProviderFactory, KeyProviderRegistrationError, KeyProviderRegistry,
};
use temps_core::EncryptionService;

static REGISTRY: LazyLock<Mutex<KeyProviderRegistry>> = LazyLock::new(Mutex::default);

pub(crate) fn register(
    factory: Arc<dyn KeyProviderFactory>,
) -> Result<(), KeyProviderRegistrationError> {
    REGISTRY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .register(factory)
}

/// The provider the installation in `data_dir` uses.
pub(crate) fn chosen(data_dir: &Path) -> Result<ChosenKeyProvider, KeyProviderFileError> {
    let registry = REGISTRY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    ChosenKeyProvider::read(data_dir, &registry)
}

/// What `temps setup` does before it stores its first user, as the first start
/// of a server does: an installation with a user is not new, and is not given a
/// provider only because its file names one.
pub(crate) async fn store_first_data_key(
    data_dir: &Path,
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
) -> anyhow::Result<()> {
    let provider = chosen(data_dir)?.build(&encryption).await?;
    let keys = DataKeys::new(db, encryption, provider);
    keys.open().await?;
    keys.ensure_derivation_key().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sea_orm::EntityTrait;
    use temps_core::data_keys::DataKey;
    use temps_core::key_provider::{
        KeyBinding, KeyProvider, KeyProviderError, KeyProviderSettings, KeyRef, WrappedKey,
    };
    use temps_entities::encryption_data_key_wraps;

    /// Its key is this installation's own, under another name.
    struct NamedApart(temps_core::key_provider::LocalKeyProvider, KeyRef);

    #[async_trait]
    impl KeyProvider for NamedApart {
        fn key_ref(&self) -> &KeyRef {
            &self.1
        }

        async fn wrap(
            &self,
            key: &DataKey,
            binding: &KeyBinding,
        ) -> Result<WrappedKey, KeyProviderError> {
            self.0.wrap(key, binding).await
        }

        async fn unwrap(
            &self,
            wrapped: &WrappedKey,
            binding: &KeyBinding,
        ) -> Result<DataKey, KeyProviderError> {
            self.0.unwrap(wrapped, binding).await
        }
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    struct FromOutside;

    #[async_trait]
    impl KeyProviderFactory for FromOutside {
        fn name(&self) -> &str {
            "from-outside"
        }

        async fn build(
            &self,
            _: &KeyProviderSettings,
        ) -> Result<Arc<dyn KeyProvider>, KeyProviderError> {
            let sealing = EncryptionService::new(KEY).unwrap().local_key_provider();
            Ok(Arc::new(NamedApart(
                sealing,
                KeyRef::new(self.name(), "one"),
            )))
        }
    }

    fn name_the_provider(data_dir: &Path) {
        let path = data_dir.join(temps_config::key_provider_file::KEY_PROVIDER_FILE);
        std::fs::write(&path, "version = 1\nprovider = \"from-outside\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    /// One test, because what is registered lasts as long as the process.
    #[tokio::test]
    async fn a_new_installation_can_name_a_provider_registered_before_the_start() {
        let data_dir = tempfile::tempdir().unwrap();
        assert_eq!(chosen(data_dir.path()).unwrap().name(), "local");

        name_the_provider(data_dir.path());
        assert!(matches!(
            chosen(data_dir.path()),
            Err(KeyProviderFileError::UnknownProvider { .. })
        ));

        crate::register_key_provider(Arc::new(FromOutside)).unwrap();
        assert_eq!(chosen(data_dir.path()).unwrap().name(), "from-outside");
        assert!(crate::register_key_provider(Arc::new(FromOutside)).is_err());

        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
            {
                eprintln!("skipping: no test database ({error:#})");
                return;
            }
            Err(error) => panic!("could not migrate a test database: {error:#}"),
        };
        let db = database.connection_arc();
        let encryption = Arc::new(EncryptionService::new(KEY).unwrap());
        // Setup, then its first user, then setup again.
        store_first_data_key(data_dir.path(), db.clone(), encryption.clone())
            .await
            .unwrap();
        database
            .execute_sql("INSERT INTO users (name, email) VALUES ('Example', 'user@example.com')")
            .await
            .unwrap();
        store_first_data_key(data_dir.path(), db.clone(), encryption)
            .await
            .unwrap();
        let wraps = encryption_data_key_wraps::Entity::find()
            .all(db.as_ref())
            .await
            .unwrap();
        let mut refs: Vec<&str> = wraps.iter().map(|wrap| wrap.key_ref.as_str()).collect();
        refs.sort_unstable();
        assert_eq!(refs.len(), 2, "{refs:?}");
        assert_eq!(refs[0], "from-outside:one");
        assert!(refs[1].starts_with("local:"), "{refs:?}");
    }
}
