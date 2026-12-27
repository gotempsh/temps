// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;

use super::*;
use crate::data_keys::{DataKeys, Unopened};
use crate::installation_key_doubt::{self, installation_key_is_recorded};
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
    for column in ENCRYPTED_COLUMNS {
        database
            .connection_arc()
            .query_all(rows_with_secrets(column, Some(1), &[]))
            .await
            .unwrap_or_else(|error| panic!("{}.{}: {error}", column.table, column.column));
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

    async fn project_id(&self) -> i32 {
        use sea_orm::EntityTrait;
        temps_entities::projects::Entity::find()
            .one(self.database.connection_arc().as_ref())
            .await
            .unwrap()
            .expect("there is a project")
            .id
    }

    async fn salt(&self, key: &EncryptionService) {
        self.run(&format!(
            "INSERT INTO analytics_identity_salts (day, salt) VALUES ('2026-01-01', '{}') \
             ON CONFLICT (day) DO UPDATE SET salt = excluded.salt",
            key.encrypt_string("salt").unwrap()
        ))
        .await;
    }

    /// An event of the project, and one its project's own key sealed.
    async fn workflow_event(&self, key: &EncryptionService) {
        self.run(
            "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, \
             updated_at, project_id) SELECT 'e', 'e', 'e', 'e.example.com', '[]', now(), now(), \
             id FROM projects LIMIT 1",
        )
        .await;
        use sea_orm::EntityTrait;
        let environment = temps_entities::environments::Entity::find()
            .one(self.database.connection_arc().as_ref())
            .await
            .unwrap()
            .expect("there is an environment");
        let (project, environment) = (environment.project_id, environment.id);
        let data = format!(
            "temps-workflows/v1|project:{project}|environment:{environment}|\
             run:00000000-0000-0000-0000-000000000000|event|4:paid|2:42"
        );
        let sealed = key.encrypt_with_aad(b"{}", data.as_bytes()).unwrap();
        self.run(&format!(
            "INSERT INTO workflow_events (project_id, environment_id, name, event_key, \
             payload_encrypted, source) VALUES \
             ({project}, {environment}, 'paid', '42', '{sealed}', 'api'), \
             ({project}, {environment}, 'paid', '43', 'pk1:id:sealed', 'api')"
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

/// Half of the entered secrets were sealed with each key.
async fn half_and_half() -> Option<Server> {
    let server = Server::new().await?;
    server.project().await;
    for n in 0..3 {
        server.secret(&format!("A_{n}"), &server.right).await;
        server.secret(&format!("B_{n}"), &server.wrong).await;
    }
    Some(server)
}

/// Neither key is recorded, whichever comes first and whatever is saved with it.
#[tokio::test]
async fn an_unclear_result_is_not_decided_by_what_is_saved_later() {
    for first_is_a in [true, false] {
        let Some(server) = half_and_half().await else {
            return;
        };
        let (first, other) = if first_is_a {
            (&server.right, &server.wrong)
        } else {
            (&server.wrong, &server.right)
        };
        assert!(!server.start(first).await);
        let doubt = server.doubt().await.expect("it is in doubt at once");
        assert_eq!((doubt.first_opened, doubt.first_tried), (3, 6));

        for n in 0..5 {
            server.secret(&format!("SAVED_{n}"), first).await;
        }
        for key in [other, first, other, first] {
            assert!(!server.start(key).await, "first is A: {first_is_a}");
        }
        let later = server.doubt().await.expect("it still is");
        assert_eq!((later.first_opened, later.first_tried), (3, 6));
        assert_eq!((later.values_opened, later.values_tried), (8, 11));

        // Somebody decides, by deleting what one of them does not open.
        let left = if first_is_a { "B_%" } else { "A_%" };
        server
            .run(&format!("DELETE FROM secrets WHERE key LIKE '{left}'"))
            .await;
        assert!(server.start(first).await);
    }
}

/// The other key is accepted as well once nothing is left that it does not open.
#[tokio::test]
async fn an_unclear_result_is_decided_for_the_other_key_too() {
    let Some(server) = half_and_half().await else {
        return;
    };
    let old = server.right.encrypt_string("value").unwrap();
    server.mcp_server("of-a", &[old]).await;
    assert!(!server.start(&server.right).await);
    server.run("DELETE FROM secrets WHERE key LIKE 'A_%'").await;
    assert!(!server.start(&server.wrong).await, "the MCP server is left");
    let doubt = server.doubt().await.unwrap();
    assert_eq!((doubt.values_opened, doubt.values_tried), (3, 4));
    server.run("DELETE FROM project_mcp_definitions").await;
    assert!(server.start(&server.wrong).await);
}

/// Only some values are remembered of a column with many. All of these can be of
/// one key that opens far fewer than half of them.
#[tokio::test]
async fn remembered_values_do_not_stand_for_the_ones_that_are_not() {
    for opened_by_the_first in [40, 0] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        let third = EncryptionService::new(&"c".repeat(64)).unwrap();
        for n in 0..35 {
            server.secret(&format!("RIGHT_{n}"), &server.right).await;
        }
        for n in 35..100 - opened_by_the_first {
            server.secret(&format!("THIRD_{n}"), &third).await;
        }
        for n in 0..opened_by_the_first {
            server.secret(&format!("WRONG_{n}"), &server.wrong).await;
        }
        assert!(!server.start(&server.wrong).await);
        let doubt = server.doubt().await.expect("it is on record");
        assert_eq!(
            (doubt.first_opened, doubt.first_tried),
            (opened_by_the_first, 100)
        );
        assert!(
            !server.start(&server.right).await,
            "it opens 35 of 100, and the first {opened_by_the_first}"
        );
    }
}

/// The original key is taken back on its own, also when more was saved with the
/// wrong one than there was, and there is too much to remember all of it.
#[tokio::test]
async fn the_original_key_of_many_values_is_taken_back() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    for n in 0..30 {
        server.secret(&format!("BEFORE_{n}"), &server.right).await;
    }
    assert!(!server.start(&server.wrong).await);
    for n in 0..40 {
        server.secret(&format!("SINCE_{n}"), &server.wrong).await;
    }
    assert!(!server.start(&server.wrong).await);
    assert!(server.start(&server.right).await);
}

/// `temps doctor` of this release, before its migrations ran.
#[tokio::test]
async fn a_doubt_of_an_earlier_version_is_read() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("BEFORE", &server.right).await;
    assert!(!server.start(&server.wrong).await);
    for name in ["SINCE_1", "SINCE_2"] {
        server.secret(name, &server.wrong).await;
    }
    server
        .run("ALTER TABLE encryption_key_doubts DROP COLUMN first_opened, DROP COLUMN first_tried")
        .await;
    let db = server.database.connection_arc();
    assert_eq!(
        try_installation_key(db.as_ref(), &server.wrong)
            .await
            .unwrap(),
        KeyEvidence::OpensTooFew {
            opened: 2,
            tried: 3,
            columns: vec!["secrets.value".to_string()],
        }
    );
    assert_eq!(
        try_installation_key(db.as_ref(), &server.right)
            .await
            .unwrap(),
        KeyEvidence::Opens
    );
}

/// A few values the first key sealed itself do not keep the right one out.
#[tokio::test]
async fn the_other_key_is_right_when_it_opened_most_from_the_start() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    for n in 0..4 {
        server.secret(&format!("A_{n}"), &server.right).await;
    }
    server.secret("B", &server.wrong).await;
    assert!(!server.start(&server.wrong).await);
    for n in 0..9 {
        server.secret(&format!("SAVED_{n}"), &server.wrong).await;
    }
    assert!(!server.start(&server.wrong).await);
    assert!(server.start(&server.right).await);
}

/// Nobody entered anything. What Temps replaces by itself is not proof while an
/// old workspace value does not open.
#[tokio::test]
async fn a_replaced_value_does_not_outweigh_an_old_workspace_value() {
    for made_by_an_earlier_release in [false, true] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        server.unused_value(&server.right).await;
        server.salt(&server.right).await;
        if made_by_an_earlier_release {
            server.salt(&server.wrong).await;
            server.cluster_ca(&server.wrong).await;
        }
        assert!(!server.start(&server.wrong).await);
        server.salt(&server.wrong).await;
        for _ in 0..2 {
            assert!(!server.start(&server.wrong).await);
        }
        // With as much from each, nobody can tell.
        assert_eq!(
            server.start(&server.right).await,
            !made_by_an_earlier_release
        );
    }
}

/// Only a workflow's data shows the key: its project's key, or a payload from
/// before projects had one.
#[tokio::test]
async fn workflow_data_shows_the_key() {
    let id = "11111111-1111-4111-8111-111111111111";
    for has_project_key in [true, false] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        if has_project_key {
            let project = server.project_id().await;
            let wrapped = server.right.create_project_data_key(project, id).unwrap();
            server
                .run(&format!(
                    "INSERT INTO workflow_project_keys (id, project_id, wrapped_key) \
                     VALUES ('{id}', {project}, '{wrapped}')"
                ))
                .await;
        } else {
            server.workflow_event(&server.right).await;
        }
        assert!(!server.start(&server.wrong).await, "{has_project_key}");
        assert!(server.doubt().await.is_some(), "it is in doubt at once");
        server.cluster_ca(&server.wrong).await;
        server.salt(&server.wrong).await;
        for _ in 0..2 {
            assert!(!server.start(&server.wrong).await, "{has_project_key}");
        }
        assert!(server.start(&server.right).await, "{has_project_key}");
    }
}

/// A new column that is tied to its row is either tried or said to be left out.
#[test]
fn every_column_tied_to_its_row_is_accounted_for() {
    for column in ENCRYPTED_COLUMNS {
        let is_tied = matches!(
            column.binding,
            temps_core::stored_encryption::Binding::Row(_)
        );
        let is_known =
            associated_data(column).is_some() || NOT_TRIED.contains(&(column.table, column.column));
        assert_eq!(is_tied, is_known, "{}.{}", column.table, column.column);
    }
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
