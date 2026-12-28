// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The key providers this program has ([`crate::register_key_provider`]),
//! which one an installation uses, and how a server starts with it.

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use clap::Args;
use sea_orm::DatabaseConnection;
use temps_config::data_keys::{DataKeyError, DataKeys, Unopened};
use temps_config::key_provider_file::{ChosenKeyProvider, KeyProviderFileError};
use temps_config::key_provider_wait::{
    KeyProviderAway, KeyProviderWait, WaitError, KEY_PROVIDER_STARTUP_WAIT,
};
use temps_config::vault_key_provider::VaultKeyProviderFactory;
use temps_core::key_provider::{
    KeyProvider, KeyProviderFactory, KeyProviderRegistrationError, KeyProviderRegistry,
};
use temps_core::{AuditLogger, AuditOperation, EncryptionService};
use tracing::error;

/// The exit code of a server whose key provider stayed away (`EX_UNAVAILABLE`).
/// Every other failed start ends with 1.
pub(crate) const KEY_PROVIDER_AWAY_EXIT_CODE: i32 = 69;

static REGISTRY: LazyLock<Mutex<KeyProviderRegistry>> = LazyLock::new(|| {
    let mut registry = KeyProviderRegistry::default();
    // Cannot fail: it is the first, under a valid name (tested).
    if let Err(error) = registry.register(Arc::new(VaultKeyProviderFactory)) {
        error!(%error, "The Vault key provider is not available");
    }
    Mutex::new(registry)
});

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
    keys.open(Unopened::Refuse).await?;
    keys.ensure_derivation_key().await?;
    Ok(())
}

/// Open the stored data keys for a command that runs and exits, before it reads
/// or seals a value. One attempt: whoever typed the command is there to repeat
/// it.
pub(crate) async fn open_for_command(
    data_dir: &Path,
    db: &sea_orm::DatabaseConnection,
    encryption: &EncryptionService,
) -> anyhow::Result<()> {
    let provider = chosen(data_dir)?.build(encryption).await?;
    temps_config::data_keys::open_data_keys(db, encryption, provider.as_ref(), Unopened::Refuse)
        .await?;
    Ok(())
}

/// The exit code for `error` when it has one of its own.
pub(crate) fn exit_code(error: &anyhow::Error) -> Option<i32> {
    error
        .downcast_ref::<KeyProviderAway>()
        .map(|_| KEY_PROVIDER_AWAY_EXIT_CODE)
}

#[derive(Args, Clone, Copy, Debug, Default)]
pub struct DataKeyArgs {
    /// Start even though stored data keys do not open with this server's
    /// encryption key or key provider.
    ///
    /// Without it the server stops, because what those keys protect is
    /// unreadable and the names and signatures Temps derives can change. With
    /// it, the server starts, logs an error, and records it in the audit log.
    /// The keys are tried again every minute. Remove the flag once they open.
    ///
    /// A flag only, with no environment variable: it is for one start, not a
    /// setting to leave behind. A self-update does not pass it on.
    #[arg(long)]
    pub start_with_unopened_data_keys: bool,
}

/// A server start that needs the data keys.
pub(crate) struct ServerKeys {
    server: &'static str,
    data_dir: std::path::PathBuf,
    chosen: ChosenKeyProvider,
    args: DataKeyArgs,
    wait: KeyProviderWait,
    /// Why the keys this process goes on without did not open.
    unopened: Option<StartedWithUnopenedKeys>,
}

impl ServerKeys {
    /// `server` is the command, as an operator types it.
    pub(crate) fn new(
        server: &'static str,
        data_dir: &Path,
        args: DataKeyArgs,
    ) -> Result<Self, KeyProviderFileError> {
        Ok(Self {
            server,
            data_dir: data_dir.to_path_buf(),
            chosen: chosen(data_dir)?,
            args,
            wait: KeyProviderWait::new(KEY_PROVIDER_STARTUP_WAIT),
            unopened: None,
        })
    }

    pub(crate) fn provider_name(&self) -> &str {
        self.chosen.name()
    }

    /// Build the provider, waiting for one that is away.
    pub(crate) async fn build(
        &mut self,
        encryption: &EncryptionService,
    ) -> anyhow::Result<Arc<dyn KeyProvider>> {
        let chosen = &self.chosen;
        self.wait
            .run(chosen.name(), || chosen.build(encryption))
            .await
            .map_err(stop)
    }

    /// Open the stored keys, waiting for a provider that is away. One that
    /// does not open stops the start, unless the operator said otherwise.
    pub(crate) async fn open(&mut self, keys: &DataKeys) -> anyhow::Result<()> {
        let failure = match self
            .wait
            .run(self.chosen.name(), || keys.open(Unopened::Refuse))
            .await
        {
            Ok(_) => return Ok(()),
            Err(failure) => failure,
        };
        let is_unopened = match &failure {
            WaitError::Failed(error) => error.is_unopened_key(),
            WaitError::Away(_) => true,
        };
        if !is_unopened {
            return Err(stop(failure));
        }
        if !self.args.start_with_unopened_data_keys {
            return Err(match failure {
                WaitError::Away(away) => away.into(),
                WaitError::Failed(error) => self.refusal(&error),
            });
        }
        let opened = keys.open(Unopened::Report).await?;
        error!(
            key_provider = self.chosen.name(),
            unopened = opened.unopened.len(),
            opened = opened.opened,
            reason = %failure,
            "Starting with data keys that do not open, because of \
             --start-with-unopened-data-keys: what they protect is unreadable, and derived names \
             and signatures can differ"
        );
        let encrypts_with = keys
            .is_in_spite_of_the_record()
            .then(|| (keys.own_key(), self.key_file()));
        if let Some((key, key_file)) = &encrypts_with {
            error!(
                key,
                key_file,
                "Another encryption key than this server's is on record as the one of this \
                 installation. As long as the server runs in spite of that \
                 (--start-with-unopened-data-keys), it encrypts new secrets with the key in \
                 {key_file}, and the key on record does not open them"
            );
        }
        let (key, key_file) = encrypts_with.unzip();
        self.unopened = Some(StartedWithUnopenedKeys {
            source: self.server,
            key_provider: self.chosen.name().to_string(),
            data_keys: opened.unopened,
            reason: failure.to_string(),
            encrypts_with: key,
            key_file,
        });
        Ok(())
    }

    /// Where this server's encryption key is read from.
    fn key_file(&self) -> String {
        match temps_config::installation_key_source(&self.data_dir) {
            Ok(Some(source)) => source.location(),
            Ok(None) | Err(_) => self.data_dir.join("encryption_key").display().to_string(),
        }
    }

    /// Store the derivation key unless there is one, waiting for a provider
    /// that is away.
    pub(crate) async fn ensure_derivation_key(&mut self, keys: &DataKeys) -> anyhow::Result<()> {
        if self.unopened.is_some() {
            // Keys that do not open are keys that exist, and the provider was
            // waited for already.
            return Ok(());
        }
        self.wait
            .run(self.chosen.name(), || keys.ensure_derivation_key())
            .await
            .map_err(stop)
    }

    /// The same for a process that took over from another one, which may write
    /// only now. It serves already, so a failure does not stop it: until a later
    /// start records the key, nothing stored is encrypted on its own.
    pub(crate) async fn ensure_derivation_key_after_handoff(mut self, keys: Arc<DataKeys>) {
        if let Err(error) = self.ensure_derivation_key(&keys).await {
            error!(
                %error,
                "Could not check and record this server's encryption key after taking over from \
                 the previous version. The next start tries again"
            );
        }
    }

    /// Record a start without some of the keys, once the database can take it.
    /// The server starts also when that fails: it is how an operator gets in.
    pub(crate) async fn audit(&mut self, audit: &dyn AuditLogger) {
        if let Some(event) = self.unopened.take() {
            if let Err(error) = audit.create_audit_log(&event).await {
                error!(
                    operation = START_WITH_UNOPENED_KEYS,
                    %error,
                    "Failed to write the audit event"
                );
            }
        }
    }

    fn refusal(&self, error: &DataKeyError) -> anyhow::Error {
        let server = self.server;
        let is_the_key_file = self.chosen.name() == temps_core::key_provider::LOCAL_KEY_PROVIDER
            || matches!(error, DataKeyError::OtherInstallationKey { .. });
        let fix = if let DataKeyError::NoActiveKey { .. } = error {
            "Restore the table encryption_data_keys from a database backup.".to_string()
        } else if is_the_key_file {
            "Put the original encryption_key file back, or point TEMPS_DATA_DIR at the data \
             directory that has it. A control plane backup carries the key: restore it with \
             `temps backup restore`."
                .to_string()
        } else {
            format!(
                "Check that key provider '{}' still accepts this server's credential and holds the \
                 key that wrapped the data keys (`temps doctor` checks it), and start Temps again.",
                self.chosen.name()
            )
        };
        anyhow::anyhow!(
            "{error}.\n\n\
             Temps did not start: values in the database would be unreadable, and names and \
             signatures derived from the key would change. Nothing was changed. {fix}\n\n\
             To start without what those keys protect, run `{server}` once with \
             --start-with-unopened-data-keys. That is recorded in the audit log."
        )
    }
}

fn stop<E: std::error::Error + Send + Sync + 'static>(error: WaitError<E>) -> anyhow::Error {
    match error {
        WaitError::Failed(error) => error.into(),
        WaitError::Away(away) => away.into(),
    }
}

const START_WITH_UNOPENED_KEYS: &str = "SERVER_STARTED_WITH_UNOPENED_DATA_KEYS";

#[derive(Debug, serde::Serialize)]
struct StartedWithUnopenedKeys {
    source: &'static str,
    key_provider: String,
    data_keys: Vec<String>,
    reason: String,
    /// The fingerprint of the key that encrypts new secrets although another one
    /// is on record, and where it is read from.
    #[serde(skip_serializing_if = "Option::is_none")]
    encrypts_with: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_file: Option<String>,
}

impl AuditOperation for StartedWithUnopenedKeys {
    fn operation_type(&self) -> String {
        START_WITH_UNOPENED_KEYS.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        None
    }
    fn ip_address(&self) -> Option<String> {
        None
    }
    fn user_agent(&self) -> &str {
        crate::commands::recovery::HOST_USER_AGENT
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        serde_json::to_string(self).map_err(|source| temps_core::AuditError::Serialize {
            operation: START_WITH_UNOPENED_KEYS.to_string(),
            source,
        })
    }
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

    fn name_the_provider(data_dir: &Path, name: &str) {
        let path = data_dir.join(temps_config::key_provider_file::KEY_PROVIDER_FILE);
        std::fs::write(&path, format!("version = 1\nprovider = \"{name}\"\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn a_key_provider_file_can_name_vault() {
        let data_dir = tempfile::tempdir().unwrap();
        name_the_provider(data_dir.path(), "vault");
        assert_eq!(chosen(data_dir.path()).unwrap().name(), "vault");
        name_the_provider(data_dir.path(), "vualt");
        // The other test may have registered one of its own by now.
        match chosen(data_dir.path()).err().unwrap() {
            KeyProviderFileError::UnknownProvider {
                name, available, ..
            } => {
                assert_eq!(name, "vualt");
                assert!(available.iter().any(|known| known == "local"));
                assert!(available.iter().any(|known| known == "vault"));
            }
            error => panic!("not refused by its name: {error}"),
        }
    }

    /// One test, because what is registered lasts as long as the process.
    #[tokio::test]
    async fn a_new_installation_can_name_a_provider_registered_before_the_start() {
        let data_dir = tempfile::tempdir().unwrap();
        assert_eq!(chosen(data_dir.path()).unwrap().name(), "local");

        name_the_provider(data_dir.path(), "from-outside");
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
        // One data key for each purpose, each wrapped by both providers.
        let purposes = temps_core::data_keys::KeyPurpose::ALL.len();
        let (outside, local): (Vec<&str>, Vec<&str>) = refs
            .iter()
            .partition(|key_ref| **key_ref == "from-outside:one");
        assert_eq!(outside.len(), purposes, "{refs:?}");
        assert_eq!(local.len(), purposes, "{refs:?}");
        assert!(local.iter().all(|key_ref| key_ref.starts_with("local:")));
    }

    const OTHER_KEY: &str = "fedcba9876543210fedcba9876543210";

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(String, String)>>);

    #[async_trait]
    impl AuditLogger for Recorded {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    /// Start as a server whose key file holds `key`.
    async fn start(
        db: &Arc<sea_orm::DatabaseConnection>,
        key: &str,
        anyway: bool,
        audit: &Recorded,
    ) -> anyhow::Result<()> {
        let data_dir = tempfile::tempdir()?;
        let args = DataKeyArgs {
            start_with_unopened_data_keys: anyway,
        };
        let mut server = ServerKeys::new("temps serve", data_dir.path(), args)?;
        let encryption = Arc::new(EncryptionService::new(key)?);
        let provider = server.build(&encryption).await?;
        let keys = DataKeys::new(db.clone(), encryption, provider);
        server.open(&keys).await?;
        server.ensure_derivation_key(&keys).await?;
        server.audit(audit).await;
        Ok(())
    }

    #[tokio::test]
    async fn a_key_file_of_another_installation_stops_the_server_unless_told_otherwise() {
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
        let audit = Recorded::default();
        // The first start, and a restart, with the right key: unchanged.
        for anyway in [false, false, true] {
            start(&db, KEY, anyway, &audit).await.expect("it starts");
        }
        assert!(audit.0.lock().unwrap().is_empty());

        let error = start(&db, OTHER_KEY, false, &audit).await.unwrap_err();
        assert_eq!(exit_code(&error), None);
        let message = error.to_string();
        for part in [
            "did not start",
            "encryption_key",
            "--start-with-unopened-data-keys",
        ] {
            assert!(message.contains(part), "{message}");
        }
        assert!(audit.0.lock().unwrap().is_empty());

        start(&db, OTHER_KEY, true, &audit)
            .await
            .expect("the operator asked for it");
        let recorded = audit.0.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, START_WITH_UNOPENED_KEYS);
        assert!(
            recorded[0].1.contains("\"source\":\"temps serve\""),
            "{recorded:?}"
        );
        let other = EncryptionService::new(OTHER_KEY).unwrap();
        let entry: serde_json::Value = serde_json::from_str(&recorded[0].1).unwrap();
        assert_eq!(
            entry["encrypts_with"],
            other.local_key_provider().key_ref().as_str()
        );
        assert!(
            entry["key_file"]
                .as_str()
                .is_some_and(|file| file.ends_with("encryption_key")),
            "{entry}"
        );

        // Nothing was replaced: the right key still starts.
        start(&db, KEY, false, &audit).await.expect("it starts");
    }

    /// Its provider is not there, and nothing after that asks for it again.
    #[tokio::test]
    async fn an_operator_can_start_without_the_provider() {
        struct Away(KeyRef);

        #[async_trait]
        impl KeyProvider for Away {
            fn key_ref(&self) -> &KeyRef {
                &self.0
            }
            async fn wrap(
                &self,
                _: &DataKey,
                _: &KeyBinding,
            ) -> Result<WrappedKey, KeyProviderError> {
                panic!("nothing new is wrapped")
            }
            async fn unwrap(
                &self,
                _: &WrappedKey,
                _: &KeyBinding,
            ) -> Result<DataKey, KeyProviderError> {
                Err(KeyProviderError::Unavailable {
                    provider: "example".to_string(),
                    reason: "connection refused".to_string(),
                })
            }
        }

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
        let key_ref = KeyRef::new("example", "one");
        let there = NamedApart(encryption.local_key_provider(), key_ref.clone());
        DataKeys::new(db.clone(), encryption.clone(), Arc::new(there))
            .ensure_derivation_key()
            .await
            .unwrap();

        // Another process, which has nothing open yet.
        let encryption = Arc::new(EncryptionService::new(KEY).unwrap());
        let keys = DataKeys::new(db, encryption, Arc::new(Away(key_ref)));
        let data_dir = tempfile::tempdir().unwrap();
        for anyway in [false, true] {
            let mut server = ServerKeys::new(
                "temps serve",
                data_dir.path(),
                DataKeyArgs {
                    start_with_unopened_data_keys: anyway,
                },
            )
            .unwrap();
            server.wait = KeyProviderWait::new(std::time::Duration::ZERO);
            let opened = server.open(&keys).await;
            if !anyway {
                let error = opened.unwrap_err();
                assert_eq!(exit_code(&error), Some(KEY_PROVIDER_AWAY_EXIT_CODE));
                continue;
            }
            opened.expect("the operator asked for it");
            server.wait = KeyProviderWait::new(std::time::Duration::ZERO);
            server
                .ensure_derivation_key(&keys)
                .await
                .expect("nothing is created");
            let audit = Recorded::default();
            server.audit(&audit).await;
            let recorded = audit.0.lock().unwrap().clone();
            assert_eq!(recorded.len(), 1);
            assert!(
                !recorded[0].1.contains("encrypts_with"),
                "the key is the one on record: {recorded:?}"
            );
        }
    }

    /// An update without a restart: the process before it did not know this
    /// step, so there is no record yet.
    #[tokio::test]
    async fn a_process_that_took_over_records_the_key_it_runs_with() {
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
        let provider = Arc::new(encryption.local_key_provider());
        let keys = Arc::new(DataKeys::new(db.clone(), encryption.clone(), provider));
        let data_dir = tempfile::tempdir().unwrap();
        let server =
            ServerKeys::new("temps serve", data_dir.path(), DataKeyArgs::default()).unwrap();
        server.ensure_derivation_key_after_handoff(keys).await;
        assert!(
            temps_config::installation_key_is_recorded(db.as_ref(), &encryption)
                .await
                .unwrap()
        );
    }

    #[test]
    fn only_a_provider_that_stays_away_has_its_own_exit_code() {
        let away = KeyProviderAway {
            provider: "example".to_string(),
            waited_seconds: 120,
            attempts: 9,
            last: "connection refused".to_string(),
        };
        let error = stop(WaitError::<DataKeyError>::Away(away));
        assert_eq!(exit_code(&error), Some(KEY_PROVIDER_AWAY_EXIT_CODE));
        let error = stop(WaitError::Failed(DataKeyError::NoInstallationId));
        assert_eq!(exit_code(&error), None);
        // A supervisor told apart from an update that asks for a restart.
        assert_ne!(
            KEY_PROVIDER_AWAY_EXIT_CODE,
            crate::commands::serve::self_update::RESTART_EXIT_CODE
        );
    }
}
