// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::EntityTrait;
use temps_config::installation_key_is_recorded;
use temps_core::EncryptionService;
use temps_test_utils::TestDatabase;

use super::*;

const ORIGINAL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A server that runs with another key than the one of its stored secret, and
/// its data directory.
async fn in_doubt() -> Option<(TestDatabase, tempfile::TempDir, Arc<EncryptionService>)> {
    if !crate::server_secrets::shell_secret_variables().is_empty() {
        eprintln!("Skipping: this environment sets the installation secrets");
        return None;
    }
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            eprintln!("Skipping: no database and no container runtime: {error:#}");
            return None;
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    };
    let original = EncryptionService::new(ORIGINAL).unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO notification_providers \
             (name, provider_type, config, enabled, created_at, updated_at) \
             VALUES ('mail', 'email', '{}', true, now(), now())",
            original.encrypt_string("{}").unwrap()
        ))
        .await
        .unwrap();
    let data_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        data_dir.path().join(temps_config::ENCRYPTION_KEY_FILE),
        OTHER,
    )
    .unwrap();
    std::fs::write(data_dir.path().join("auth_secret"), ORIGINAL).unwrap();
    let running = Arc::new(EncryptionService::new(OTHER).unwrap());
    server(&database, &running)
        .ensure_derivation_key()
        .await
        .expect("the server starts");
    Some((database, data_dir, running))
}

fn server(database: &TestDatabase, encryption: &Arc<EncryptionService>) -> DataKeys {
    DataKeys::new(
        database.connection_arc(),
        encryption.clone(),
        Arc::new(encryption.local_key_provider()),
    )
}

fn args(database: &TestDatabase, data_dir: &tempfile::TempDir, confirm: &str) -> KeepArgs {
    KeepArgs {
        database: DatabaseArgs {
            database_url: Some(database.database_url.clone()),
        },
        data_dir: Some(data_dir.path().to_path_buf()),
        confirm: Some(confirm.to_string()),
    }
}

#[tokio::test]
async fn the_command_keeps_the_key_of_the_server_and_says_so_in_the_audit_log() {
    let Some((database, data_dir, running)) = in_doubt().await else {
        return;
    };
    let db = database.connection_arc();
    let keys = server(&database, &running);
    assert!(running.encrypt_string("entered").is_err());

    // Of another key: somebody looked at another server.
    let another = args(&database, &data_dir, "local:0123456789abcdef");
    let refused = another.run().await.unwrap_err().to_string();
    assert!(refused.contains("local:0123456789abcdef"), "{refused}");
    assert!(!installation_key_is_recorded(db.as_ref(), &running)
        .await
        .unwrap());

    let own = keys.own_key();
    args(&database, &data_dir, &own)
        .run()
        .await
        .expect("it is kept");
    assert!(installation_key_is_recorded(db.as_ref(), &running)
        .await
        .unwrap());
    let entries = temps_entities::audit_logs::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].operation_type, ENCRYPTION_KEY_KEPT);
    assert_eq!(entries[0].user_id, None);
    let data: serde_json::Value = serde_json::from_str(&entries[0].data).unwrap();
    assert_eq!(data["key"], own);
    assert_eq!(data["source"], "temps encryption-key keep");
    assert_eq!(
        (&data["secrets_opened"], &data["secrets_tried"]),
        (&0.into(), &1.into())
    );

    // The running server goes on without a restart.
    keys.look_for_decision().await.unwrap();
    running.encrypt_string("entered").expect("it saves again");

    let again = args(&database, &data_dir, &own).run().await.unwrap_err();
    assert!(again.to_string().contains("on record"), "{again}");
}

#[tokio::test]
async fn the_command_does_not_decide_without_its_audit_entry() {
    let Some((database, data_dir, running)) = in_doubt().await else {
        return;
    };
    database
        .execute_sql(
            "ALTER TABLE audit_logs ADD CONSTRAINT full_disk CHECK (operation_type = 'none')",
        )
        .await
        .unwrap();
    let own = server(&database, &running).own_key();
    let refused = args(&database, &data_dir, &own).run().await.unwrap_err();
    assert!(refused.to_string().contains("audit"), "{refused}");
    assert!(
        !installation_key_is_recorded(database.connection_arc().as_ref(), &running)
            .await
            .unwrap()
    );
}

#[test]
fn the_operator_reads_what_is_lost_first() {
    let text = facts(
        &KeptKey {
            key_ref: "local:0123456789abcdef".to_string(),
            secrets_opened: 1,
            secrets_tried: 5,
            unopened: vec!["secrets.value".to_string()],
            not_judged: vec!["git_providers.auth_config".to_string()],
        },
        "/data/encryption_key (from the service)",
    );
    for part in [
        "local:0123456789abcdef",
        "/data/encryption_key",
        "1 of the 5",
        "secrets.value",
        "git_providers.auth_config",
        "put it back",
        "entered again",
        "will not start with another encryption_key file",
        "cannot be undone",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

#[test]
fn nothing_but_yes_keeps_the_key() {
    let asked = |answer: &str| {
        let mut question = Vec::new();
        let mut answer = std::io::Cursor::new(answer.to_string());
        let decided = decision(None, "local:a", Some(&mut answer), &mut question).unwrap();
        assert!(!question.is_empty());
        decided
    };
    assert_eq!(asked("yes\n").as_deref(), Some("local:a"));
    for no in ["", "\n", "y\n", "no\n"] {
        assert_eq!(asked(no), None, "{no:?}");
    }
    // Nobody is there to ask.
    let refused = decision(None, "local:a", None, &mut Vec::new()).unwrap_err();
    assert!(
        refused.to_string().contains("--confirm local:a"),
        "{refused}"
    );
    let named = decision(Some("local:b".into()), "local:a", None, &mut Vec::new()).unwrap();
    assert_eq!(named.as_deref(), Some("local:b"));
}
