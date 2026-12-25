// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The key providers this program has ([`crate::register_key_provider`]) and
//! which one an installation uses.

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use temps_config::key_provider_file::{ChosenKeyProvider, KeyProviderFileError};
use temps_core::key_provider::{
    KeyProviderFactory, KeyProviderRegistrationError, KeyProviderRegistry,
};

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

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use temps_core::key_provider::{KeyProvider, KeyProviderError, KeyProviderSettings};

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
            Err(KeyProviderError::Unavailable {
                provider: self.name().to_string(),
                reason: "only its name is used here".to_string(),
            })
        }
    }

    #[test]
    fn a_provider_registered_before_the_start_can_be_named_by_an_installation() {
        let data_dir = tempfile::tempdir().unwrap();
        assert_eq!(chosen(data_dir.path()).unwrap().name(), "local");

        let path = data_dir
            .path()
            .join(temps_config::key_provider_file::KEY_PROVIDER_FILE);
        std::fs::write(&path, "version = 1\nprovider = \"from-outside\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(matches!(
            chosen(data_dir.path()),
            Err(KeyProviderFileError::UnknownProvider { .. })
        ));

        crate::register_key_provider(Arc::new(FromOutside)).unwrap();
        assert_eq!(chosen(data_dir.path()).unwrap().name(), "from-outside");
        assert!(crate::register_key_provider(Arc::new(FromOutside)).is_err());
    }
}
