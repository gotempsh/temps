// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use super::*;
use crate::data_keys::{DataKeys, Unopened};
use crate::installation_key_doubt::{self, installation_key_is_recorded};
use sea_orm::ConnectionTrait;
use temps_core::stored_encryption::ENCRYPTED_COLUMNS;
use temps_test_utils::TestDatabase;

async fn migrated() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            println!("Skipping: no database and no container runtime: {error:#}");
            None
        }
        Err(error) => panic!("could not migrate a test database: {error:#}"),
    }
}

#[tokio::test]
async fn a_key_is_judged_by_the_secrets_it_opens() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    let right = EncryptionService::new(&"a".repeat(64)).unwrap();
    let wrong = EncryptionService::new(&"b".repeat(64)).unwrap();
    let of = |evidence: Result<KeyEvidence, DbErr>| evidence.expect("the secrets are read");
    let opens_none = |columns: &[&str]| KeyEvidence::OpensNone {
        tried: 1,
        columns: columns.iter().map(ToString::to_string).collect(),
    };
    let nothing = of(try_installation_key(db.as_ref(), &right).await);
    assert_eq!(nothing, KeyEvidence::NothingStored);

    // A token that may be plain is not a secret that does not open.
    let stored = &database;
    let run = |sql: String| async move {
        stored.execute_sql(&sql).await.expect("it is stored");
    };
    run(
        "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
         webhook_secret, is_active, is_default, created_at, updated_at) \
         VALUES ('g', 'gitea', 'pat', '{\"token\":\"plain\"}', 'plain', true, false, \
         now(), now())"
            .to_string(),
    )
    .await;
    let plain = of(try_installation_key(db.as_ref(), &right).await);
    assert_eq!(plain, KeyEvidence::NothingStored);

    // All there is on an installation nobody has set up any further.
    run(format!(
        "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{}')",
        right.encrypt_string("salt").unwrap()
    ))
    .await;
    let salt = "analytics_identity_salts.salt";
    assert_eq!(
        of(try_installation_key(db.as_ref(), &right).await),
        KeyEvidence::Opens
    );
    assert_eq!(
        of(try_installation_key(db.as_ref(), &wrong).await),
        opens_none(&[salt])
    );

    // The wrong key wrote today's, and it still opens nothing else.
    run(format!(
        "UPDATE analytics_identity_salts SET salt = '{}'",
        wrong.encrypt_string("salt").unwrap()
    ))
    .await;
    run(format!(
        "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, \
         '{{\"multi_node\":{{\"cluster_ca_key_encrypted\":\"{}\"}}}}', now(), now()) \
         ON CONFLICT (id) DO UPDATE SET data = excluded.data",
        right.encrypt_string("ca").unwrap()
    ))
    .await;
    assert_eq!(
        of(try_installation_key(db.as_ref(), &wrong).await),
        opens_none(&["settings.data"])
    );
    assert_eq!(
        of(try_installation_key(db.as_ref(), &right).await),
        KeyEvidence::Opens
    );
}

/// Every query names a table and a column there are, and a type it can
/// compare.
#[tokio::test]
async fn every_listed_column_can_be_looked_at() {
    let Some(database) = migrated().await else {
        return;
    };
    let db = database.connection_arc();
    for column in ENCRYPTED_COLUMNS {
        let name = format!("{}.{}", column.table, column.column);
        let rows = rows_with_secrets(db.as_ref(), column, &[])
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap_or_else(|| panic!("{name} is not there"));
        db.query_all(rows)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
}

/// Two keys, and what a server with either does at a start.
struct Server {
    database: TestDatabase,
    right: Arc<EncryptionService>,
    wrong: Arc<EncryptionService>,
}

impl Server {
    async fn new() -> Option<Self> {
        Some(Self {
            database: migrated().await?,
            right: Arc::new(EncryptionService::new(&"a".repeat(64)).unwrap()),
            wrong: Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap()),
        })
    }

    async fn run(&self, sql: &str) {
        self.database.execute_sql(sql).await.expect(sql);
    }

    /// The first thing a start does, before anything seals a value. Returns
    /// whether the key may encrypt what is stored.
    async fn start(&self, key: &Arc<EncryptionService>) -> bool {
        let db = self.database.connection_arc();
        DataKeys::new(db.clone(), key.clone(), Arc::new(key.local_key_provider()))
            .ensure_derivation_key()
            .await
            .expect("the server starts");
        installation_key_is_recorded(db.as_ref(), key)
            .await
            .unwrap()
    }

    fn settings(&self) -> crate::ConfigService {
        let config = crate::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            "postgresql://test@localhost/test".to_string(),
            None,
            None,
        )
        .unwrap();
        crate::ConfigService::new(Arc::new(config), self.database.connection_arc())
    }

    async fn doubt(&self) -> Option<temps_entities::encryption_key_doubts::Model> {
        installation_key_doubt::current(self.database.connection_arc().as_ref())
            .await
            .unwrap()
    }

    /// A definition with one encrypted value per entry of `sealed`.
    async fn mcp_server(&self, slug: &str, sealed: &[String]) {
        let env = sealed
            .iter()
            .enumerate()
            .map(|(n, value)| (format!("V{n}"), format!("temps-encrypted-v1:{value}")))
            .collect::<std::collections::BTreeMap<_, _>>();
        self.run(&format!(
            "INSERT INTO project_mcp_definitions (project_id, slug, name, config, created_at, \
             updated_at) SELECT id, '{slug}', '{slug}', '{}', now(), now() FROM projects LIMIT 1",
            serde_json::json!({ "env": env })
        ))
        .await;
    }

    async fn project(&self) {
        self.run(
            "INSERT INTO projects (name, slug, repo_name, repo_owner, directory, main_branch, \
             preset, created_at, updated_at) VALUES ('p', 'p', 'r', 'o', '/', 'main', \
             'dockerfile', now(), now())",
        )
        .await;
    }

    async fn s3_source(&self, name: &str, key: &EncryptionService) {
        self.run(&format!(
            "INSERT INTO s3_sources (name, bucket_name, access_key_id, secret_key, region, \
             bucket_path, created_at, updated_at) VALUES ('{name}', 'b', '{}', '{}', 'r', '/', \
             now(), now())",
            key.encrypt_string("id").unwrap(),
            key.encrypt_string("secret").unwrap()
        ))
        .await;
    }

    async fn secret(&self, name: &str, key: &EncryptionService) {
        self.run(&format!(
            "INSERT INTO secrets (project_id, key, value, created_at, updated_at) \
             SELECT id, '{name}', '{}', now(), now() FROM projects LIMIT 1",
            key.encrypt_string("value").unwrap()
        ))
        .await;
    }

    async fn certificate(&self, domain: &str, key: &EncryptionService) {
        self.run(&format!(
            "INSERT INTO domains (domain, status, private_key, created_at, updated_at) \
             VALUES ('{domain}', 'active', '{}', now(), now())",
            key.encrypt_string("key").unwrap()
        ))
        .await;
    }

    /// One no release uses any more, of the one project there is.
    async fn unused_value(&self, key: &EncryptionService) {
        self.run(
            "INSERT INTO users (name, email, created_at, updated_at) \
             VALUES ('u', 'user@example.com', now(), now())",
        )
        .await;
        self.run(&format!(
            "INSERT INTO workspace_sessions (project_id, user_id, preview_password_encrypted) \
             SELECT p.id, u.id, '{}' FROM projects p, users u",
            key.encrypt_string("old").unwrap()
        ))
        .await;
    }

    async fn cluster_ca(&self, key: &EncryptionService) {
        self.run(&format!(
            "INSERT INTO settings (id, data, created_at, updated_at) VALUES (1, \
             '{{\"multi_node\":{{\"cluster_ca_key_encrypted\":\"{}\"}}}}', now(), now()) \
             ON CONFLICT (id) DO UPDATE SET data = excluded.data",
            key.encrypt_string("ca").unwrap()
        ))
        .await;
    }
}

/// An installation from before the cluster CA: what the wrong key seals after
/// its start never makes it the right one.
#[tokio::test]
async fn a_value_sealed_since_a_doubtful_start_is_no_proof() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let value = |key: &EncryptionService| key.encrypt_string("value").unwrap();
    server.mcp_server("before", &[value(&server.right)]).await;

    assert!(!server.start(&server.wrong).await);
    let doubt = server.doubt().await.expect("it is on record");
    assert_eq!((doubt.values_opened, doubt.values_tried), (0, 1));
    assert_eq!(
        doubt.unopened_columns,
        serde_json::json!(["project_mcp_definitions.config"])
    );

    // An earlier release makes a CA with it, and someone saves more than there
    // was.
    server.cluster_ca(&server.wrong).await;
    server
        .mcp_server(
            "since",
            &std::array::from_fn::<_, 5, _>(|_| value(&server.wrong)),
        )
        .await;
    server.s3_source("since", &server.wrong).await;
    for _ in 0..2 {
        assert!(
            !server.start(&server.wrong).await,
            "still not the right one"
        );
    }
    let later = server.doubt().await.expect("it is still on record");
    assert_eq!(later.judged_by, doubt.judged_by);
    assert_eq!(later.noted_at, doubt.noted_at);
    assert!(later.last_start_at > doubt.last_start_at);

    assert!(server.start(&server.right).await);
    assert_eq!(server.doubt().await, None);
    let refused = DataKeys::new(
        server.database.connection_arc(),
        server.wrong.clone(),
        Arc::new(server.wrong.local_key_provider()),
    )
    .open(Unopened::Refuse)
    .await;
    assert!(refused.is_err(), "the other key does not start any more");
}

/// The wrong key file, somebody saves secrets, and the server starts again: what
/// the key sealed itself never makes it the installation's own, also when it
/// replaced every value the first start was judged by.
#[tokio::test]
async fn a_key_never_proves_itself_with_what_was_saved_with_it() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let old = server.right.encrypt_string("value").unwrap();
    server
        .mcp_server("before", std::slice::from_ref(&old))
        .await;
    let more = REMEMBERED_PER_COLUMN + 5;
    for n in 0..more {
        server.s3_source(&format!("old-{n}"), &server.right).await;
    }
    assert!(!server.start(&server.wrong).await);

    // One more is saved, and then each of them is entered again.
    server.s3_source("new", &server.wrong).await;
    assert!(!server.start(&server.wrong).await);
    let entered = server.wrong.encrypt_string("again").unwrap();
    server
        .run(&format!(
            "UPDATE s3_sources SET access_key_id = '{entered}', secret_key = '{entered}'"
        ))
        .await;
    assert!(!server.start(&server.wrong).await, "the MCP server is left");

    // That one is gone as well, but there is another nobody remembered.
    server.run("DELETE FROM project_mcp_definitions").await;
    server.mcp_server("another", &[old]).await;
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await);
        let doubt = server.doubt().await.expect("still in doubt");
        assert_eq!(
            doubt.unopened_columns,
            serde_json::json!(["project_mcp_definitions.config"])
        );
    }

    // The right file is back.
    assert!(server.start(&server.right).await);
    assert_eq!(server.doubt().await, None);
}

/// The values of the first doubtful start are gone, and one nobody remembered
/// is left. More starts do not turn what the key sealed since then into proof,
/// neither for it nor against the right one.
#[tokio::test]
async fn a_restart_does_not_accept_a_key_while_a_secret_does_not_open() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("OLD", &server.right).await;
    assert!(!server.start(&server.wrong).await);

    server.run("DELETE FROM secrets").await;
    server.secret("LEFT", &server.right).await;
    for n in 0..REMEMBERED_PER_COLUMN + 5 {
        server.secret(&format!("NEW_{n}"), &server.wrong).await;
    }
    for _ in 0..3 {
        assert!(!server.start(&server.wrong).await);
        let doubt = server.doubt().await.expect("still in doubt");
        let opened = REMEMBERED_PER_COLUMN as i32 + 5;
        assert_eq!(
            (doubt.values_opened, doubt.values_tried),
            (opened, opened + 1)
        );
    }
    assert!(server.start(&server.right).await, "the right file is back");
}

/// Nothing was ever entered, and there are more of the values Temps made than
/// are remembered.
#[tokio::test]
async fn a_restart_does_not_accept_a_key_while_a_made_value_does_not_open() {
    let Some(server) = Server::new().await else {
        return;
    };
    let sealed = server.right.encrypt_string("key").unwrap();
    server
        .run(&format!(
            "INSERT INTO domains (domain, status, private_key, created_at, updated_at) \
             SELECT 'd' || n || '.example.com', 'active', '{sealed}' , now(), now() \
             FROM generate_series(1, {}) n",
            REMEMBERED_PER_COLUMN + 1
        ))
        .await;
    // Each has its own nonce.
    for n in 1..=REMEMBERED_PER_COLUMN + 1 {
        let sealed = server.right.encrypt_string("key").unwrap();
        server
            .run(&format!(
                "UPDATE domains SET private_key = '{sealed}' WHERE domain = 'd{n}.example.com'"
            ))
            .await;
    }
    assert!(!server.start(&server.wrong).await);
    let remembered = server.doubt().await.unwrap().judged_by[0]["starts"].clone();
    for start in remembered.as_array().unwrap() {
        server
            .run(&format!(
                "DELETE FROM domains WHERE starts_with(private_key, '{}')",
                start.as_str().unwrap()
            ))
            .await;
    }
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await, "one is left");
    }
    assert!(server.start(&server.right).await);
}

/// The original key is lost, and one value of it is left that no release uses
/// any more and nobody can delete.
#[tokio::test]
async fn an_unused_value_of_a_lost_key_does_not_keep_the_next_one_out() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.unused_value(&server.right).await;
    assert!(!server.start(&server.wrong).await, "it shows the key");
    server.run("DELETE FROM encryption_key_doubts").await;

    server.secret("OLD", &server.right).await;
    assert!(!server.start(&server.wrong).await);
    server.run("DELETE FROM secrets").await;
    server.secret("NEW", &server.wrong).await;
    assert!(server.start(&server.wrong).await);
}

/// With that key, only the certificate code sealed something.
#[tokio::test]
async fn a_certificate_does_not_stand_in_for_what_was_entered() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.unused_value(&server.right).await;
    assert!(!server.start(&server.wrong).await);
    server.certificate("new.example.com", &server.wrong).await;
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await, "nobody entered it");
    }
    assert!(server.start(&server.right).await);
}

/// Nothing was entered, and there are more copies of old certificates than are
/// remembered. A new certificate is not one of the values that decided.
#[tokio::test]
async fn a_certificate_does_not_stand_in_for_what_is_not_remembered() {
    let Some(server) = Server::new().await else {
        return;
    };
    for n in 0..=REMEMBERED_PER_COLUMN {
        server
            .run(&format!(
                "INSERT INTO tls_acme_certificates (domain, certificate, private_key, \
                 expires_at, issued_at) VALUES ('d{n}.example.com', 'c', '{}', now(), now())",
                server.right.encrypt_string("once").unwrap()
            ))
            .await;
    }
    assert!(!server.start(&server.wrong).await);
    server.certificate("new.example.com", &server.wrong).await;
    let remembered = server.doubt().await.unwrap().judged_by[0]["starts"].clone();
    for start in remembered.as_array().unwrap() {
        server
            .run(&format!(
                "DELETE FROM tls_acme_certificates WHERE starts_with(private_key, '{}')",
                start.as_str().unwrap()
            ))
            .await;
    }
    assert!(!server.start(&server.wrong).await, "one is left");
    server.run("DELETE FROM tls_acme_certificates").await;
    assert!(server.start(&server.wrong).await, "none is left");
}

/// Two control planes, each with another wrong file, start at the same time.
#[tokio::test]
async fn starts_at_the_same_time_remember_both_keys() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("OLD", &server.right).await;
    let other = EncryptionService::new(&"c".repeat(64)).unwrap();
    let db = server.database.connection_arc();
    let one = judge(db.as_ref(), &server.wrong).await.unwrap();
    // The other notes its own first, and the first value is gone by then.
    let two = judge(db.as_ref(), &other).await.unwrap();
    installation_key_doubt::note(db.as_ref(), &other, &two)
        .await
        .unwrap();
    let noted = server.doubt().await.unwrap().judged_by;
    let one = Judgement {
        remember: Some(Vec::new()),
        ..one
    };
    installation_key_doubt::note(db.as_ref(), &server.wrong, &one)
        .await
        .unwrap();
    let doubt = server.doubt().await.unwrap();
    assert_eq!(doubt.judged_by, noted, "what the other noted stays");
    let keys = [&other, server.wrong.as_ref()].map(installation_key_doubt::own_key);
    assert_eq!(doubt.key_refs, serde_json::json!(keys));

    server.run("DELETE FROM encryption_key_doubts").await;
    let (first, second) = tokio::join!(
        installation_key_doubt::note(db.as_ref(), &other, &two),
        installation_key_doubt::note(db.as_ref(), &server.wrong, &one)
    );
    first.and(second).unwrap();
    let kept = server.doubt().await.unwrap().key_refs;
    assert_eq!(kept.as_array().unwrap().len(), 2, "{kept}");
}

/// The same, but that key is lost and its last secret is given up.
#[tokio::test]
async fn a_doubted_key_is_accepted_once_it_opens_every_secret() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("LEFT", &server.right).await;
    server.cluster_ca(&server.right).await;
    assert!(!server.start(&server.wrong).await);
    server.secret("NEW", &server.wrong).await;
    server.secret("ANOTHER", &server.wrong).await;
    assert!(!server.start(&server.wrong).await, "most of them open");

    server.run("DELETE FROM secrets WHERE key = 'LEFT'").await;
    assert!(server.start(&server.wrong).await);
}

/// The first rows of a column are leftovers of an earlier key. They are what
/// the wrong key's start remembers, and most of all the others open.
#[tokio::test]
async fn leftovers_among_the_remembered_values_do_not_keep_the_right_key_out() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let earlier = EncryptionService::new(&"c".repeat(64)).unwrap();
    for n in 0..REMEMBERED_PER_COLUMN {
        server.secret(&format!("LEFT_{n}"), &earlier).await;
    }
    for n in 0..REMEMBERED_PER_COLUMN * 2 {
        server.secret(&format!("OWN_{n}"), &server.right).await;
    }
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await);
    }
    assert!(server.start(&server.right).await);
}

/// Nothing was saved at all: what the server made itself is no proof either.
#[tokio::test]
async fn a_key_never_proves_itself_with_what_the_server_made() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let old = server.right.encrypt_string("value").unwrap();
    server.mcp_server("before", &[old]).await;
    for _ in 0..3 {
        assert!(!server.start(&server.wrong).await);
        server.cluster_ca(&server.wrong).await;
    }
    assert!(server.start(&server.right).await);
}

/// The file is swapped after the right key went on record. A server started in
/// spite of that must know that its key is another one, with nothing else
/// stored that would show it.
#[tokio::test]
async fn a_key_file_swapped_later_is_compared_with_the_record() {
    let Some(server) = Server::new().await else {
        return;
    };
    assert!(server.start(&server.right).await);
    let db = server.database.connection_arc();
    let swapped = DataKeys::new(
        db.clone(),
        server.wrong.clone(),
        Arc::new(server.wrong.local_key_provider()),
    );
    assert!(swapped.open(Unopened::Refuse).await.is_err());

    // `--start-with-unopened-data-keys`
    swapped.open(Unopened::Report).await.unwrap();
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await);
    }
    let doubted = installation_key_doubt::installation_key_is_doubted;
    assert!(doubted(db.as_ref(), &server.wrong).await.unwrap());
    let refused = crate::cluster_ca::ensure_cluster_ca(&server.settings(), &server.wrong).await;
    assert!(matches!(
        refused,
        Err(crate::cluster_ca::ClusterCaError::KeyDoubted)
    ));

    assert!(server.start(&server.right).await);
    assert!(!doubted(db.as_ref(), &server.right).await.unwrap());
}

/// The key is lost: with the old values gone, the new key is the right one.
#[tokio::test]
async fn a_new_key_is_recorded_once_the_values_of_the_lost_one_are_gone() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.s3_source("old", &server.right).await;
    assert!(!server.start(&server.wrong).await);

    server.run("DELETE FROM s3_sources").await;
    server.s3_source("new", &server.wrong).await;

    assert!(server.start(&server.wrong).await);
    assert_eq!(server.doubt().await, None);
}

/// Leftovers of an earlier key do not keep a healthy server from encrypting,
/// and a few values of its own do not make a wrong key right.
#[tokio::test]
async fn most_of_the_entered_values_decide() {
    for (opened, unopened, fits) in [(3, 1, true), (1, 1, false), (1, 3, false)] {
        let Some(server) = Server::new().await else {
            return;
        };
        for n in 0..opened {
            server.s3_source(&format!("own-{n}"), &server.right).await;
        }
        for n in 0..unopened {
            server.s3_source(&format!("left-{n}"), &server.wrong).await;
        }
        // Temps made these itself, so they do not count next to what was entered.
        server.cluster_ca(&server.right).await;

        assert_eq!(
            server.start(&server.right).await,
            fits,
            "{opened} open and {unopened} do not"
        );
        // Two secrets each.
        let counts = server
            .doubt()
            .await
            .map(|doubt| (doubt.values_opened, doubt.values_tried));
        assert_eq!(
            counts,
            (!fits).then_some((opened * 2, (opened + unopened) * 2))
        );
    }
}

/// Neither right nor wrong after a look at the first rows only.
#[tokio::test]
async fn every_value_is_tried() {
    let Some(server) = Server::new().await else {
        return;
    };
    let left = server.wrong.encrypt_string("left").unwrap();
    let own = server.right.encrypt_string("own").unwrap();
    for (count, sealed) in [(200, left), (300, own)] {
        server
            .run(&format!(
                "INSERT INTO s3_sources (name, bucket_name, access_key_id, secret_key, region, \
                 bucket_path, created_at, updated_at) \
                 SELECT 's', 'b', '{sealed}', '{sealed}', 'r', '/', now(), now() \
                 FROM generate_series(1, {count})"
            ))
            .await;
    }
    // Most of the first ones open with the other key, which opens 200 of 500.
    assert!(!server.start(&server.wrong).await);
    let doubt = server.doubt().await.unwrap();
    assert_eq!((doubt.values_opened, doubt.values_tried), (400, 1000));
    assert!(server.start(&server.right).await);
}

/// An earlier release encrypted a value with one key and then with another.
#[tokio::test]
async fn a_key_that_opens_only_the_outside_of_a_value_is_not_the_right_one() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let inside = format!(
        "temps-encrypted-v1:{}",
        server.right.encrypt_string("value").unwrap()
    );
    server
        .mcp_server("twice", &[server.wrong.encrypt_string(&inside).unwrap()])
        .await;
    assert!(!server.start(&server.wrong).await);
}

/// A value a data key sealed says nothing about the key file, whichever it is.
#[tokio::test]
async fn a_value_sealed_with_a_data_key_does_not_decide() {
    use temps_core::data_keys::{DataKey, KeyId, KeyPurpose, KeyRing};
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let with_data_key = EncryptionService::new(&"a".repeat(64)).unwrap();
    let id = KeyId::generate().unwrap();
    let mut ring = KeyRing::default();
    ring.insert(
        id.clone(),
        KeyPurpose::ProviderCredentials,
        DataKey::generate().unwrap(),
    );
    ring.activate(KeyPurpose::ProviderCredentials, id);
    with_data_key.install_data_keys(ring);
    let sealed = with_data_key
        .encrypt_string_in("project_mcp_definitions.config/env", "value")
        .unwrap();
    assert!(sealed.starts_with("tk1:"), "{sealed}");
    // An earlier release takes it for plain, and encrypts it with any key.
    let twice = server.wrong.encrypt_string(&sealed).unwrap();
    server.mcp_server("new", &[sealed]).await;

    let db = server.database.connection_arc();
    for key in [&server.right, &server.wrong] {
        let evidence = try_installation_key(db.as_ref(), key).await.unwrap();
        assert_eq!(evidence, KeyEvidence::CannotTell);
        assert!(!server.start(key).await, "it is not recorded unseen");
        assert!(server.doubt().await.is_none());
    }

    // That a key opens the outside of such a value is no proof for it.
    server.mcp_server("twice", &[twice]).await;
    assert_eq!(
        try_installation_key(db.as_ref(), &server.wrong)
            .await
            .unwrap(),
        KeyEvidence::CannotTell
    );
    assert!(!server.start(&server.wrong).await);
    server
        .run("DELETE FROM project_mcp_definitions WHERE slug = 'twice'")
        .await;

    // One value the key file sealed decides beside them.
    let old = server.right.encrypt_string("value").unwrap();
    server.mcp_server("old", &[old]).await;
    assert_eq!(
        try_installation_key(db.as_ref(), &server.wrong)
            .await
            .unwrap(),
        KeyEvidence::OpensNone {
            tried: 1,
            columns: vec!["project_mcp_definitions.config".to_string()],
        }
    );
    assert!(server.start(&server.right).await);
}

/// With nothing to compare with, the key goes on record before it encrypts
/// anything, and another file does not start any more.
#[tokio::test]
async fn the_first_key_is_recorded_before_there_is_a_secret() {
    let Some(server) = Server::new().await else {
        return;
    };
    assert!(server.start(&server.wrong).await);
    let other = DataKeys::new(
        server.database.connection_arc(),
        server.right.clone(),
        Arc::new(server.right.local_key_provider()),
    );
    assert!(other.open(Unopened::Refuse).await.is_err());
}

/// The cluster CA has to last, so none is made with a key that does not fit.
#[tokio::test]
async fn no_cluster_ca_is_made_until_the_key_fits() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.s3_source("old", &server.right).await;
    let settings = server.settings();

    server.start(&server.wrong).await;
    let refused = crate::cluster_ca::ensure_cluster_ca(&settings, &server.wrong).await;
    assert!(
        matches!(refused, Err(crate::cluster_ca::ClusterCaError::KeyDoubted)),
        "{:?}",
        refused.err()
    );

    server.start(&server.right).await;
    crate::cluster_ca::ensure_cluster_ca(&settings, &server.right)
        .await
        .expect("it is made with the right key");
}

/// Every name in the list is a column there is.
#[test]
fn the_columns_temps_fills_itself_are_listed_columns() {
    for (table, name, _) in NOT_JUST_ENTERED {
        assert!(
            ENCRYPTED_COLUMNS
                .iter()
                .any(|column| column.table == *table && column.column == *name),
            "{table}.{name}"
        );
    }
}
