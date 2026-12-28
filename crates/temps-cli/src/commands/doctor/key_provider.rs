// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What protects the data keys, whether it answers, and whether it opens the
//! keys this installation stored: what decides if `temps serve` starts.

use std::path::Path;

use sea_orm::{DatabaseConnection, DbErr};
use temps_config::data_keys::{open_data_keys, probe, OpenedKeys, Unopened};
use temps_config::key_provider_file::{KeyProviderFileError, KEY_PROVIDER_FILE};
use temps_config::{
    try_installation_key, ConfigServiceError, InspectedSecret, KeyEvidence, Unclear,
};
use temps_core::key_provider::LOCAL_KEY_PROVIDER;
use temps_core::EncryptionService;

use super::{unverifiable, CheckResult};

const PROVIDER: &str = "Provider";
const DATA_KEYS: &str = "Data keys";

pub(super) async fn check(
    data_dir: &Path,
    encryption_key: &Result<InspectedSecret, ConfigServiceError>,
    db: Option<&DatabaseConnection>,
) -> Vec<(&'static str, CheckResult)> {
    let chosen = match crate::key_providers::chosen(data_dir) {
        Ok(chosen) => chosen,
        Err(KeyProviderFileError::Read { path, source })
            if source.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            return vec![(PROVIDER, unverifiable(&path))];
        }
        Err(error) => return vec![(PROVIDER, would_not_start(&error))],
    };
    let name = chosen.name();
    // The data directory's own checks already say what is wrong with the key.
    let encryption = match encryption_key {
        Ok(InspectedSecret::Found { value, .. }) => EncryptionService::new(value).ok(),
        Ok(InspectedSecret::NotCreatedYet { .. }) | Err(_) => None,
    };
    let Some(encryption) = encryption else {
        return vec![(
            PROVIDER,
            CheckResult::Info(format!(
                "'{name}', not checked: this server's encryption key could not be read"
            )),
        )];
    };
    let provider = match chosen.build(&encryption).await {
        Ok(provider) => provider,
        Err(error) => return vec![(PROVIDER, would_not_start(&error))],
    };

    let mut checks = Vec::new();
    if name == LOCAL_KEY_PROVIDER {
        checks.push((
            PROVIDER,
            CheckResult::Info(format!(
                "The encryption key of this server protects the data keys. A key provider that \
                 keeps the key elsewhere is named in {}",
                data_dir.join(KEY_PROVIDER_FILE).display()
            )),
        ));
    } else {
        let key_ref = provider.key_ref();
        let result = match probe(provider.as_ref()).await {
            Ok(()) => CheckResult::Pass(format!("{key_ref} wraps and opens keys")),
            Err(error) => CheckResult::Fail(format!(
                "{error}. Check the provider and this server's credential for it, as the user \
                 `temps serve` runs as"
            )),
        };
        checks.push((PROVIDER, result));
    }
    if let Some(db) = db {
        let opened = open_data_keys(db, &encryption, provider.as_ref(), Unopened::Refuse).await;
        let result = match opened {
            Ok(OpenedKeys {
                opened: 0,
                unopened,
            }) if unopened.is_empty() => none_stored(try_installation_key(db, &encryption).await),
            Ok(opened) if opened.unopened.is_empty() => {
                CheckResult::Pass(format!("{} stored, all open", opened.opened))
            }
            Ok(opened) => CheckResult::Warn(format!(
                "{} open, {} were added by a newer release and are not used by this one",
                opened.opened,
                opened.unopened.len()
            )),
            Err(error) if error.is_unopened_key() => would_not_start(&error),
            Err(error) => CheckResult::Fail(error.to_string()),
        };
        checks.push((DATA_KEYS, result));
    }
    checks
}

/// Before the first is stored, the secrets show whether the key is the right one.
fn none_stored(evidence: Result<KeyEvidence, DbErr>) -> CheckResult {
    match evidence {
        Ok(KeyEvidence::Unclear(unclear)) => CheckResult::Warn(in_doubt(&unclear)),
        Ok(KeyEvidence::NothingStored | KeyEvidence::Opens) => CheckResult::Info(
            "None stored yet: `temps serve` stores the first when it starts".to_string(),
        ),
        Err(error) => CheckResult::Info(format!(
            "None stored yet, and whether the encryption key opens the secrets in the database \
             could not be checked: {error}"
        )),
    }
}

fn in_doubt(unclear: &Unclear) -> String {
    let mut text = format!(
        "It is not clear whether this server's encryption key is the right one: it opens {} of \
         the {} stored secrets",
        unclear.opened, unclear.tried
    );
    if !unclear.columns.is_empty() {
        text.push_str(&format!(" (not some in {})", unclear.columns.join(", ")));
    }
    if !unclear.not_judged.is_empty() {
        text.push_str(&format!(
            ". Some in {} cannot be judged",
            unclear.not_judged.join(", ")
        ));
    }
    text.push_str(
        ". If another encryption_key file belongs here, put that one back. If this is the right \
         one, or the original is lost, keep it with `temps encryption-key keep` and enter the \
         secrets that do not open again",
    );
    text
}

fn would_not_start(error: &dyn std::error::Error) -> CheckResult {
    CheckResult::Fail(format!("`temps serve` would not start: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_config::SecretSource;

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    fn key(data_dir: &Path) -> Result<InspectedSecret, ConfigServiceError> {
        Ok(InspectedSecret::Found {
            source: SecretSource::DataDir {
                path: data_dir.join("encryption_key"),
            },
            value: KEY.to_string(),
        })
    }

    #[tokio::test]
    async fn the_default_is_named_and_says_where_another_provider_goes() {
        let data_dir = tempfile::tempdir().unwrap();
        let checks = check(data_dir.path(), &key(data_dir.path()), None).await;
        assert!(
            matches!(&checks[..], [(PROVIDER, CheckResult::Info(text))]
                if text.contains(KEY_PROVIDER_FILE)),
            "{checks:?}"
        );
    }

    #[test]
    fn a_first_data_key_is_only_promised_when_the_next_start_stores_it() {
        let text = |evidence| match none_stored(Ok(evidence)) {
            CheckResult::Info(text) => text,
            other => panic!("{other:?}"),
        };
        for stores_it in [KeyEvidence::NothingStored, KeyEvidence::Opens] {
            assert!(text(stores_it).ends_with("when it starts"));
        }
    }

    #[test]
    fn a_key_in_doubt_is_reported_with_what_speaks_against_it() {
        let checked = none_stored(Ok(KeyEvidence::Unclear(Unclear {
            opened: 1,
            tried: 4,
            columns: vec!["secrets.value".into(), "s3_sources.secret_key".into()],
            not_judged: vec!["git_providers.auth_config".into()],
        })));
        let CheckResult::Warn(text) = checked else {
            panic!("{checked:?}");
        };
        for part in [
            "1 of the 4 stored secrets",
            "not some in secrets.value, s3_sources.secret_key",
            "git_providers.auth_config cannot be judged",
            "temps encryption-key keep",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[tokio::test]
    async fn a_key_that_opens_no_secret_is_reported() {
        let database = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) =>
            {
                println!("Skipping: no database and no container runtime: {error:#}");
                return;
            }
            Err(error) => panic!("could not migrate a test database: {error:#}"),
        };
        let data_dir = tempfile::tempdir().unwrap();
        let data_keys = || async {
            let db = database.connection_arc();
            check(data_dir.path(), &key(data_dir.path()), Some(db.as_ref()))
                .await
                .pop()
                .unwrap()
        };
        assert!(matches!(
            data_keys().await,
            (DATA_KEYS, CheckResult::Info(_))
        ));
        let other = EncryptionService::new(&"b".repeat(64)).unwrap();
        database
            .execute_sql(&format!(
                "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{}')",
                other.encrypt_string("salt").unwrap()
            ))
            .await
            .unwrap();
        let checked = data_keys().await;
        assert!(
            matches!(&checked, (DATA_KEYS, CheckResult::Warn(text))
                if text.contains("analytics_identity_salts.salt")),
            "{checked:?}"
        );
    }

    #[tokio::test]
    async fn a_provider_this_program_does_not_have_fails_the_check() {
        let data_dir = tempfile::tempdir().unwrap();
        let path = data_dir.path().join(KEY_PROVIDER_FILE);
        std::fs::write(&path, "version = 1\nprovider = \"elsewhere\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let checks = check(data_dir.path(), &key(data_dir.path()), None).await;
        assert!(
            matches!(&checks[..], [(PROVIDER, CheckResult::Fail(text))]
                if text.contains("would not start") && text.contains("elsewhere")),
            "{checks:?}"
        );
    }
}
