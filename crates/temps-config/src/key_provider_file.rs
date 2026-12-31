// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The key provider file: names what protects this installation's data keys.
//!
//! `key-provider.toml` in the data directory, next to the encryption key it
//! can take the place of. It is needed before the database opens, so it cannot
//! be a column. Without the file, or with `provider = "local"`, the
//! installation key protects the data keys, as it does by default.
//!
//! ```toml
//! version = 1
//! provider = "vault"
//!
//! [settings]            # the provider's own; never a credential, only
//! address = "https://vault.example.com"      # the path of a file with one
//! ```
//!
//! Everything that cannot be understood in full stops the start: reading a
//! mistake as "use the installation key" would switch the protection off
//! without anyone noticing.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data_keys::PROVIDER_TIMEOUT;
use temps_core::key_provider::{
    KeyProvider, KeyProviderError, KeyProviderFactory, KeyProviderRegistry, KeyProviderSettings,
    LOCAL_KEY_PROVIDER,
};
use temps_core::EncryptionService;

pub const KEY_PROVIDER_FILE: &str = "key-provider.toml";

/// The newest file `version` this release understands.
const SUPPORTED_VERSION: i64 = 1;

/// The largest file read: a wrong path must not fill the memory.
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum KeyProviderFileError {
    #[error("the key provider file {} cannot be read: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("the key provider file {} is not a regular file", path.display())]
    NotAFile { path: PathBuf },

    #[error(
        "the key provider file {} can be written by other users of this machine (mode {mode:03o}). \
         Whoever writes it chooses what protects the encryption keys: run `chmod 600` on it",
        path.display()
    )]
    WritableByOthers { path: PathBuf, mode: u32 },

    #[error("the key provider file {} is larger than {MAX_BYTES} bytes", path.display())]
    TooLarge { path: PathBuf },

    #[error("the key provider file {} is not valid: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },

    #[error(
        "the key provider file {} names '{name}', and this program has no key provider with that \
         name. It has: {}. Temps does not start with another one instead: correct the name, or \
         start the program that has the provider",
        path.display(),
        available.join(", ")
    )]
    UnknownProvider {
        path: PathBuf,
        name: String,
        available: Vec<String>,
    },

    #[error("key provider '{name}', named in {}, could not be set up: {source}", path.display())]
    Build {
        path: PathBuf,
        name: String,
        source: Box<KeyProviderError>,
    },

    #[error(
        "key provider '{name}', named in {}, calls its key '{key_ref}', which does not start with \
         its own name. This is a mistake in the provider",
        path.display()
    )]
    ForeignKeyRef {
        path: PathBuf,
        name: String,
        key_ref: String,
    },
}

impl KeyProviderFileError {
    /// What the provider answered, when that is what went wrong.
    pub fn provider_error(&self) -> Option<&KeyProviderError> {
        match self {
            Self::Build { source, .. } => Some(source),
            Self::Read { .. }
            | Self::NotAFile { .. }
            | Self::WritableByOthers { .. }
            | Self::TooLarge { .. }
            | Self::Invalid { .. }
            | Self::UnknownProvider { .. }
            | Self::ForeignKeyRef { .. } => None,
        }
    }
}

/// The provider an installation uses, found before its database is opened.
pub struct ChosenKeyProvider {
    named: Option<Named>,
}

struct Named {
    path: PathBuf,
    factory: Arc<dyn KeyProviderFactory>,
    settings: KeyProviderSettings,
}

impl std::fmt::Debug for ChosenKeyProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ChosenKeyProvider")
            .field(&self.name())
            .finish()
    }
}

impl ChosenKeyProvider {
    /// The provider the file in `data_dir` names, out of `registry`. A name the
    /// registry does not have is an error.
    pub fn read(
        data_dir: &Path,
        registry: &KeyProviderRegistry,
    ) -> Result<Self, KeyProviderFileError> {
        let path = data_dir.join(KEY_PROVIDER_FILE);
        let Some(text) = read_text(&path)? else {
            return Ok(Self { named: None });
        };
        let (name, values) = parse(&path, &text)?;
        if name == LOCAL_KEY_PROVIDER {
            if !values.is_empty() {
                return Err(KeyProviderFileError::Invalid {
                    path,
                    reason: format!("provider \"{LOCAL_KEY_PROVIDER}\" has no settings"),
                });
            }
            return Ok(Self { named: None });
        }
        let Some(factory) = registry.get(&name) else {
            return Err(KeyProviderFileError::UnknownProvider {
                path,
                name,
                available: registry.names().into_iter().map(str::to_string).collect(),
            });
        };
        Ok(Self {
            named: Some(Named {
                settings: KeyProviderSettings::new(values, data_dir),
                path,
                factory,
            }),
        })
    }

    pub fn name(&self) -> &str {
        self.named
            .as_ref()
            .map_or(LOCAL_KEY_PROVIDER, |named| named.factory.name())
    }

    /// Build the provider. Call it on the runtime that will use it.
    pub async fn build(
        &self,
        encryption: &EncryptionService,
    ) -> Result<Arc<dyn KeyProvider>, KeyProviderFileError> {
        let Some(Named {
            path,
            factory,
            settings,
        }) = &self.named
        else {
            return Ok(Arc::new(encryption.local_key_provider()));
        };
        let provider = tokio::time::timeout(PROVIDER_TIMEOUT, factory.build(settings))
            .await
            .unwrap_or_else(|_| {
                Err(KeyProviderError::Unavailable {
                    provider: factory.name().to_string(),
                    reason: format!("no answer within {} seconds", PROVIDER_TIMEOUT.as_secs()),
                })
            })
            .map_err(|source| KeyProviderFileError::Build {
                path: path.clone(),
                name: factory.name().to_string(),
                source: Box::new(source),
            })?;
        // The name decides which wrapped keys the provider is handed.
        if provider.key_ref().provider() != factory.name() {
            return Err(KeyProviderFileError::ForeignKeyRef {
                path: path.clone(),
                name: factory.name().to_string(),
                key_ref: provider.key_ref().to_string(),
            });
        }
        Ok(provider)
    }
}

/// The file's text, or `None` when nothing is at `path`. A link to nothing is
/// an error: the file may be on a disk that is not mounted.
fn read_text(path: &Path) -> Result<Option<String>, KeyProviderFileError> {
    let unreadable = |source| KeyProviderFileError::Read {
        path: path.to_path_buf(),
        source,
    };
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    }
    // Before opening it: opening a FIFO waits for a writer.
    if !std::fs::metadata(path).map_err(unreadable)?.is_file() {
        return Err(KeyProviderFileError::NotAFile {
            path: path.to_path_buf(),
        });
    }
    let file = std::fs::File::open(path).map_err(unreadable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = file.metadata().map_err(unreadable)?.mode() & 0o777;
        if mode & 0o022 != 0 {
            return Err(KeyProviderFileError::WritableByOthers {
                path: path.to_path_buf(),
                mode,
            });
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(KeyProviderFileError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| KeyProviderFileError::Invalid {
            path: path.to_path_buf(),
            reason: "it is not UTF-8 text".to_string(),
        })
}

type Settings = serde_json::Map<String, serde_json::Value>;

fn parse(path: &Path, text: &str) -> Result<(String, Settings), KeyProviderFileError> {
    let invalid = |reason: String| KeyProviderFileError::Invalid {
        path: path.to_path_buf(),
        reason,
    };
    // The parser's own message quotes the line, which can hold a secret
    // somebody pasted.
    let table: toml::Table = toml::from_str(text).map_err(|error: toml::de::Error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|before| before.matches('\n').count() + 1);
        invalid(match line {
            Some(line) => format!("line {line} is not valid TOML"),
            None => "it is not valid TOML".to_string(),
        })
    })?;

    let mut version = None;
    let mut provider = None;
    let mut settings = Settings::new();
    for (key, value) in table {
        match (key.as_str(), value) {
            ("version", toml::Value::Integer(number)) => version = Some(number),
            ("version", _) => return Err(invalid("`version` must be a whole number".into())),
            ("provider", toml::Value::String(name)) => provider = Some(name),
            ("provider", _) => return Err(invalid("`provider` must be a name".into())),
            ("settings", toml::Value::Table(values)) => {
                for (name, value) in values {
                    let value = serde_json::to_value(value)
                        .map_err(|_| invalid(format!("setting `{name}` cannot be read")))?;
                    settings.insert(name, value);
                }
            }
            ("settings", _) => return Err(invalid("`settings` must be a table".into())),
            (other, _) => return Err(invalid(format!("unknown name `{other}`"))),
        }
    }
    match version {
        Some(SUPPORTED_VERSION) => {}
        Some(other) => {
            return Err(invalid(format!(
                "it has version {other}, and this release reads version {SUPPORTED_VERSION}"
            )))
        }
        None => {
            return Err(invalid(format!(
                "`version = {SUPPORTED_VERSION}` is missing"
            )))
        }
    }
    provider
        .map(|name| (name, settings))
        .ok_or_else(|| invalid("`provider` is missing".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use temps_core::data_keys::DataKey;
    use temps_core::key_provider::{KeyBinding, KeyRef, WrappedKey};

    const KEY: &str = "12345678901234567890123456789012";

    struct Example {
        key_ref: KeyRef,
    }

    #[async_trait]
    impl KeyProvider for Example {
        fn key_ref(&self) -> &KeyRef {
            &self.key_ref
        }

        async fn wrap(&self, _: &DataKey, _: &KeyBinding) -> Result<WrappedKey, KeyProviderError> {
            Ok(WrappedKey::new("wrapped"))
        }

        async fn unwrap(
            &self,
            _: &WrappedKey,
            _: &KeyBinding,
        ) -> Result<DataKey, KeyProviderError> {
            Ok(DataKey::from_bytes([1; 32]))
        }
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ExampleSettings {
        key: String,
        #[serde(default)]
        calls_itself: Option<String>,
        #[serde(default)]
        never_answers: bool,
    }

    struct ExampleFactory;

    #[async_trait]
    impl KeyProviderFactory for ExampleFactory {
        fn name(&self) -> &str {
            "example"
        }

        async fn build(
            &self,
            settings: &KeyProviderSettings,
        ) -> Result<Arc<dyn KeyProvider>, KeyProviderError> {
            let settings: ExampleSettings = settings.parse(self.name())?;
            if settings.never_answers {
                std::future::pending::<()>().await;
            }
            let name = settings.calls_itself.as_deref().unwrap_or(self.name());
            Ok(Arc::new(Example {
                key_ref: KeyRef::new(name, &settings.key),
            }))
        }
    }

    fn registry() -> KeyProviderRegistry {
        let mut registry = KeyProviderRegistry::default();
        registry.register(Arc::new(ExampleFactory)).unwrap();
        registry
    }

    fn with_file(text: &str) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_PROVIDER_FILE);
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        directory
    }

    fn read(text: &str) -> Result<ChosenKeyProvider, KeyProviderFileError> {
        ChosenKeyProvider::read(with_file(text).path(), &registry())
    }

    #[tokio::test]
    async fn without_a_file_and_with_local_the_installation_key_is_the_provider() {
        let encryption = EncryptionService::new(KEY).unwrap();
        let empty = tempfile::tempdir().unwrap();
        for chosen in [
            ChosenKeyProvider::read(empty.path(), &registry()).unwrap(),
            ChosenKeyProvider::read(&empty.path().join("absent"), &registry()).unwrap(),
            read("version = 1\nprovider = \"local\"\n").unwrap(),
        ] {
            assert_eq!(chosen.name(), "local");
            assert_eq!(
                chosen.build(&encryption).await.unwrap().key_ref(),
                encryption.local_key_provider().key_ref()
            );
        }
    }

    #[tokio::test]
    async fn a_named_provider_is_built_with_the_settings_in_the_file() {
        let chosen =
            read("version = 1\nprovider = \"example\"\n[settings]\nkey = \"one\"\n").unwrap();
        assert_eq!(chosen.name(), "example");
        let provider = chosen
            .build(&EncryptionService::new(KEY).unwrap())
            .await
            .unwrap();
        assert_eq!(provider.key_ref().as_str(), "example:one");
    }

    #[test]
    fn an_unknown_name_is_refused_and_says_what_there_is() {
        let error = read("version = 1\nprovider = \"exmaple\"\n").unwrap_err();
        assert!(matches!(
            &error,
            KeyProviderFileError::UnknownProvider { name, .. } if name == "exmaple"
        ));
        let message = error.to_string();
        assert!(message.contains(KEY_PROVIDER_FILE), "{message}");
        assert!(message.contains("local, example"), "{message}");
        assert!(message.contains("does not start"), "{message}");
    }

    #[test]
    fn anything_not_understood_is_refused_without_repeating_values() {
        for (text, expected) in [
            ("", "`version = 1` is missing"),
            ("version = 1", "`provider` is missing"),
            ("provider = \"local\"", "`version = 1` is missing"),
            ("version = 2\nprovider = \"local\"", "version 2"),
            ("version = \"s3cret\"\nprovider = \"local\"", "whole number"),
            ("version = 1\nprovider = 5", "`provider` must be a name"),
            (
                "version = 1\nprovider = \"example\"\nsettings = \"s3cret\"",
                "`settings` must be a table",
            ),
            (
                "version = 1\nprovider = \"example\"\ntoken = \"s3cret\"",
                "unknown name `token`",
            ),
            (
                "version = 1\ntoken = s3cret oops",
                "line 2 is not valid TOML",
            ),
            (
                "version = 1\nprovider = \"local\"\n[settings]\ntoken = \"s3cret\"",
                "has no settings",
            ),
        ] {
            let error = read(text).unwrap_err();
            assert!(matches!(error, KeyProviderFileError::Invalid { .. }));
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(shown.contains(expected), "{text:?}: {shown}");
                assert!(!shown.contains("s3cret"), "{shown}");
            }
        }
    }

    #[tokio::test]
    async fn settings_the_provider_rejects_stop_the_start() {
        let encryption = EncryptionService::new(KEY).unwrap();
        let wrong = read("version = 1\nprovider = \"example\"\n[settings]\nkye = \"s3cret\"\n")
            .unwrap()
            .build(&encryption)
            .await
            .err()
            .expect("the settings are rejected");
        assert!(matches!(wrong, KeyProviderFileError::Build { .. }));
        let message = wrong.to_string();
        assert!(message.contains("`kye`"), "{message}");
        assert!(!message.contains("s3cret"), "{message}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_never_answers_stops_the_start_with_an_error() {
        let error = read(
            "version = 1\nprovider = \"example\"\n[settings]\nkey = \"one\"\nnever_answers = true\n",
        )
        .unwrap()
        .build(&EncryptionService::new(KEY).unwrap())
        .await
        .err()
        .expect("the wait ends");
        assert!(matches!(&error, KeyProviderFileError::Build { source, .. }
            if matches!(source.as_ref(), KeyProviderError::Unavailable { .. })));
        assert!(error.to_string().contains("30 seconds"), "{error}");
    }

    #[tokio::test]
    async fn a_provider_cannot_pass_its_key_off_as_another_providers() {
        let error = read(
            "version = 1\nprovider = \"example\"\n[settings]\nkey = \"one\"\ncalls_itself = \"local\"\n",
        )
        .unwrap()
        .build(&EncryptionService::new(KEY).unwrap())
        .await
        .err()
        .expect("the name is not the provider's");
        assert!(matches!(error, KeyProviderFileError::ForeignKeyRef { .. }));
    }

    #[test]
    fn a_directory_or_an_oversized_file_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join(KEY_PROVIDER_FILE)).unwrap();
        assert!(matches!(
            ChosenKeyProvider::read(directory.path(), &registry()),
            Err(KeyProviderFileError::NotAFile { .. })
        ));
        assert!(matches!(
            read(&"#".repeat(MAX_BYTES as usize + 1)),
            Err(KeyProviderFileError::TooLarge { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_can_write_and_a_link_to_nothing_are_refused() {
        use std::os::unix::fs::PermissionsExt;

        let directory = with_file("version = 1\nprovider = \"local\"\n");
        let path = directory.path().join(KEY_PROVIDER_FILE);
        for mode in [0o620, 0o602] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(matches!(
                ChosenKeyProvider::read(directory.path(), &registry()),
                Err(KeyProviderFileError::WritableByOthers { .. })
            ));
        }

        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/nonexistent/key-provider.toml", &path).unwrap();
        assert!(matches!(
            ChosenKeyProvider::read(directory.path(), &registry()),
            Err(KeyProviderFileError::Read { .. })
        ));
    }
}
