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
    let opens = |opened, tried, columns: &[&str]| {
        KeyEvidence::Unclear(Unclear {
            opened,
            tried,
            columns: columns.iter().map(ToString::to_string).collect(),
            not_judged: Vec::new(),
        })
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
        opens(0, 1, &[salt])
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
        opens(1, 2, &["settings.data"])
    );
    // Nobody entered anything, so it does not know better either.
    assert_eq!(
        of(try_installation_key(db.as_ref(), &right).await),
        opens(1, 2, &[salt])
    );
}

/// Every query names a table and a column there are, and a type it can
/// compare.
#[tokio::test]
async fn every_listed_column_can_be_looked_at() {
    let Some(database) = migrated().await else {
        return;
    };
    for column in columns() {
        database
            .connection_arc()
            .query_all(rows_with_secrets(column).expect("it can hold a secret"))
            .await
            .unwrap_or_else(|error| panic!("{}.{}: {error}", column.table, column.column));
    }
}

/// Two keys, and what a server with either does at a start.
pub(crate) struct Server {
    pub(crate) database: TestDatabase,
    pub(crate) right: Arc<EncryptionService>,
    pub(crate) wrong: Arc<EncryptionService>,
}

impl Server {
    pub(crate) async fn new() -> Option<Self> {
        Some(Self {
            database: migrated().await?,
            right: Arc::new(EncryptionService::new(&"a".repeat(64)).unwrap()),
            wrong: Arc::new(EncryptionService::new(&"b".repeat(64)).unwrap()),
        })
    }

    pub(crate) async fn run(&self, sql: &str) {
        self.database.execute_sql(sql).await.expect(sql);
    }

    /// The first thing a start does, before anything seals a value. Returns
    /// whether the key may encrypt what is stored.
    pub(crate) async fn start(&self, key: &Arc<EncryptionService>) -> bool {
        self.started(key).await;
        installation_key_is_recorded(self.database.connection_arc().as_ref(), key)
            .await
            .unwrap()
    }

    /// The same, for what the server does after it. It is a process of its own:
    /// `right` and `wrong` seal what they are told to, as an earlier release does.
    pub(crate) async fn started(&self, key: &Arc<EncryptionService>) -> DataKeys {
        let of = if Arc::ptr_eq(key, &self.right) {
            "a"
        } else {
            "b"
        };
        let own = Arc::new(EncryptionService::new(&of.repeat(64)).unwrap());
        let provider = Arc::new(own.local_key_provider());
        let keys = DataKeys::new(self.database.connection_arc(), own, provider);
        keys.ensure_derivation_key().await.expect("it starts");
        keys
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

    pub(crate) async fn doubt(&self) -> Option<temps_entities::encryption_key_doubts::Model> {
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

    pub(crate) async fn project(&self) {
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

    pub(crate) async fn secret(&self, name: &str, key: &EncryptionService) {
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

    async fn environment(&self) {
        self.run(
            "INSERT INTO environments (name, slug, subdomain, host, upstreams, created_at, \
             updated_at, project_id) SELECT 'e', 'e', 'e', 'e.example.com', '[]', now(), now(), \
             id FROM projects LIMIT 1",
        )
        .await;
    }

    /// An event of the project, and one its project's own key sealed.
    async fn workflow_event(&self, key: &EncryptionService) {
        self.environment().await;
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
    pub(crate) async fn unused_value(&self, key: &EncryptionService) {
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
    for n in 0..25 {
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

    // That one is gone as well, and so every value from before.
    server.run("DELETE FROM project_mcp_definitions").await;
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await);
        let doubt = server.doubt().await.expect("still in doubt");
        assert_eq!((doubt.values_opened, doubt.values_tried), (52, 52));
        assert_eq!(doubt.unopened_columns, serde_json::json!([]));
    }
    server.mcp_server("another", &[old]).await;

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
    for n in 0..25 {
        server.secret(&format!("NEW_{n}"), &server.wrong).await;
    }
    for _ in 0..3 {
        assert!(!server.start(&server.wrong).await);
        let doubt = server.doubt().await.expect("still in doubt");
        assert_eq!((doubt.values_opened, doubt.values_tried), (25, 26));
    }
    assert!(server.start(&server.right).await, "the right file is back");
}

/// The original key is lost, and what is left of it nobody can enter again or
/// delete. It is no reason for a doubt next to secrets that all open, and one
/// where there are none.
#[tokio::test]
async fn leftovers_alone_are_no_reason_for_a_doubt() {
    for entered in [true, false] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        server.unused_value(&server.wrong).await;
        server.salt(&server.wrong).await;
        server.certificate("own.example.com", &server.right).await;
        if entered {
            server.secret("OWN", &server.right).await;
        }
        assert_eq!(server.start(&server.right).await, entered);
        assert_eq!(server.doubt().await.is_some(), !entered);
    }
}

/// A server with the right key, and one secret of a key lost long ago.
#[tokio::test]
async fn one_secret_that_does_not_open_is_for_a_person_to_decide() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    for n in 0..30 {
        server.secret(&format!("OWN_{n}"), &server.right).await;
    }
    server.secret("LEFT", &server.wrong).await;
    let keys = server.started(&server.right).await;
    let doubt = server.doubt().await.expect("it is in doubt");
    assert_eq!((doubt.values_opened, doubt.values_tried), (30, 31));
    assert_eq!(doubt.unopened_columns, serde_json::json!(["secrets.value"]));
    keys.keep_key(&keys.own_key(), |_, _| Box::pin(async { Ok(()) }))
        .await
        .expect("one decision is enough");
    assert!(server.start(&server.right).await);
}

/// An old workspace value and a certificate are all there is, and a person puts a
/// new certificate in place of that one.
#[tokio::test]
async fn a_replaced_certificate_does_not_decide() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.unused_value(&server.right).await;
    server.certificate("www.example.com", &server.right).await;
    assert!(!server.start(&server.wrong).await);
    server
        .run(&format!(
            "UPDATE domains SET private_key = '{}'",
            server.wrong.encrypt_string("key").unwrap()
        ))
        .await;
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await);
    }
    assert!(server.start(&server.right).await);
}

/// Two control planes, each with another wrong file, start at the same time.
#[tokio::test]
async fn starts_at_the_same_time_remember_both_keys() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("OLD", &server.right).await;
    let other = Arc::new(EncryptionService::new(&"c".repeat(64)).unwrap());
    let db = server.database.connection_arc();
    let one = judge(db.as_ref(), &server.wrong).await.unwrap();
    let two = judge(db.as_ref(), &other).await.unwrap();
    let note = |key: Arc<EncryptionService>, judgement: Judgement| {
        let db = db.clone();
        async move {
            let KeyEvidence::Unclear(unclear) = judgement.evidence else {
                panic!("it is in doubt");
            };
            installation_key_doubt::note(db.as_ref(), &key, &unclear, judgement.values.as_deref())
                .await
                .unwrap();
        }
    };
    note(other.clone(), two).await;
    let noted = server.doubt().await.unwrap().judged_by;
    // What it saw is gone by then.
    let one = Judgement {
        values: Some(Vec::new()),
        ..one
    };
    note(server.wrong.clone(), one).await;
    let doubt = server.doubt().await.unwrap();
    assert_eq!(doubt.judged_by, noted, "what the other noted stays");
    let keys = [&other, &server.wrong].map(|key| installation_key_doubt::own_key(key));
    assert_eq!(doubt.key_refs, serde_json::json!(keys));

    server.run("DELETE FROM encryption_key_doubts").await;
    let one = judge(db.as_ref(), &server.wrong).await.unwrap();
    let two = judge(db.as_ref(), &other).await.unwrap();
    tokio::join!(note(other, two), note(server.wrong.clone(), one));
    let kept = server.doubt().await.unwrap().key_refs;
    assert_eq!(kept.as_array().unwrap().len(), 2, "{kept}");
}

/// Every value the first start did not open is gone, and there are new ones.
#[tokio::test]
async fn a_key_in_doubt_stays_so_until_a_person_decides() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("LOST", &server.right).await;
    assert!(!server.start(&server.wrong).await);
    server.run("DELETE FROM secrets").await;
    server.secret("NEW", &server.wrong).await;
    for _ in 0..2 {
        assert!(!server.start(&server.wrong).await, "it sealed that itself");
    }
    let keys = server.started(&server.wrong).await;
    keys.keep_key(&keys.own_key(), |_, _| Box::pin(async { Ok(()) }))
        .await
        .expect("a person keeps it");
    assert!(server.start(&server.wrong).await);
}

/// With nothing stored any more there is nothing to lose with any key.
#[tokio::test]
async fn a_doubt_ends_when_nothing_is_stored_any_more() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.secret("LOST", &server.right).await;
    assert!(!server.start(&server.wrong).await);
    server.run("DELETE FROM secrets").await;
    // A token it sealed itself is something, even if it may be plain.
    server
        .run(&format!(
            "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
             is_active, is_default, created_at, updated_at) VALUES ('g', 'gitea', 'pat', \
             '{{\"token\":\"{}\"}}', true, false, now(), now())",
            server.wrong.encrypt_string("token").unwrap()
        ))
        .await;
    assert!(!server.start(&server.wrong).await);
    server.run("DELETE FROM git_providers").await;
    assert!(server.start(&server.wrong).await);
    assert_eq!(server.doubt().await, None);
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

/// The last of many is the one that does not open.
#[tokio::test]
async fn every_value_is_tried() {
    let Some(server) = Server::new().await else {
        return;
    };
    let own = server.right.encrypt_string("own").unwrap();
    server
        .run(&format!(
            "INSERT INTO s3_sources (name, bucket_name, access_key_id, secret_key, region, \
             bucket_path, created_at, updated_at) \
             SELECT 's', 'b', '{own}', '{own}', 'r', '/', now(), now() \
             FROM generate_series(1, 500)"
        ))
        .await;
    server.s3_source("left", &server.wrong).await;
    assert!(!server.start(&server.right).await);
    let doubt = server.doubt().await.unwrap();
    assert_eq!((doubt.values_opened, doubt.values_tried), (1000, 1002));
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

/// Neither key is recorded, whichever comes first, however many it opens and
/// whatever is saved with it.
#[tokio::test]
async fn an_unclear_result_is_not_decided_by_what_is_saved_later() {
    for (of_a, of_b, first_is_a) in [(3, 3, true), (3, 3, false), (4, 1, true), (4, 1, false)] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        for n in 0..of_a {
            server.secret(&format!("A_{n}"), &server.right).await;
        }
        for n in 0..of_b {
            server.secret(&format!("B_{n}"), &server.wrong).await;
        }
        let (first, other, opened) = if first_is_a {
            (&server.right, &server.wrong, of_a)
        } else {
            (&server.wrong, &server.right, of_b)
        };
        assert!(!server.start(first).await);
        let doubt = server.doubt().await.expect("it is in doubt at once");
        let count = |doubt: &temps_entities::encryption_key_doubts::Model| {
            (doubt.values_opened, doubt.values_tried)
        };
        assert_eq!(count(&doubt), (opened, of_a + of_b));

        for n in 0..5 {
            server.secret(&format!("SAVED_{n}"), first).await;
        }
        for key in [other, first, other, first] {
            assert!(!server.start(key).await, "{of_a} {of_b} {first_is_a}");
        }
        let later = server.doubt().await.expect("it still is");
        assert_eq!(count(&later), (opened + 5, of_a + of_b + 5));
        assert_eq!(later.judged_by, doubt.judged_by);
    }
}

/// A value that may be plain says nothing when it does not open, for no key. It
/// only means that something else has to show it.
#[tokio::test]
async fn a_value_that_may_be_plain_is_not_a_vote() {
    let Some(server) = Server::new().await else {
        return;
    };
    let provider = |key: &EncryptionService| {
        format!(
            "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
             webhook_secret, is_active, is_default, created_at, updated_at) \
             VALUES ('g', 'gitea', 'pat', '{{\"token\":\"{}\"}}', '{}', true, false, now(), \
             now())",
            key.encrypt_string("token").unwrap(),
            // As `temps setup` stores it.
            "5f".repeat(32),
        )
    };
    server.run(&provider(&server.right)).await;
    server.run(&provider(&server.wrong)).await;
    for key in [&server.right, &server.wrong, &server.right] {
        assert!(!server.start(key).await, "each opens one of two");
        let doubt = server.doubt().await.expect("it is in doubt");
        assert_eq!((doubt.values_opened, doubt.values_tried), (0, 0));
        assert_eq!(
            doubt.not_judged,
            serde_json::json!(["git_providers.auth_config"])
        );
    }

    // Some of it does not open next to a secret that does, and none does not.
    server.run("DELETE FROM encryption_key_doubts").await;
    server.project().await;
    server.secret("OWN", &server.right).await;
    assert!(server.start(&server.right).await);
}

/// What `temps setup` leaves behind is a server like any other.
#[tokio::test]
async fn a_plain_webhook_secret_is_no_reason_for_a_doubt() {
    let Some(server) = Server::new().await else {
        return;
    };
    server
        .run(&format!(
            "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
             webhook_secret, is_active, is_default, created_at, updated_at) \
             VALUES ('GitHub', 'github', 'pat', '{{\"token\":\"{}\"}}', '{}', true, true, \
             now(), now())",
            server.right.encrypt_string("token").unwrap(),
            "0123456789abcdef".repeat(4),
        ))
        .await;
    assert!(server.start(&server.right).await);
}

/// All there is of a workflow is in blob storage, where no start looks.
#[tokio::test]
async fn a_key_nothing_can_show_is_in_doubt_at_once() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    server.environment().await;
    server
        .run(
            "INSERT INTO workflow_runs (id, project_id, environment_id, workflow_name, \
             status, has_blob_payloads) SELECT '11111111-1111-4111-8111-111111111111', \
             project_id, id, 'w', 'completed', true FROM environments",
        )
        .await;
    assert!(!server.start(&server.wrong).await);
    let doubt = server.doubt().await.expect("it is in doubt");
    assert_eq!(
        doubt.not_judged,
        serde_json::json!(["workflow_runs (blob storage)"])
    );
    let refused = crate::cluster_ca::ensure_cluster_ca(&server.settings(), &server.wrong).await;
    assert!(matches!(
        refused,
        Err(crate::cluster_ca::ClusterCaError::KeyDoubted)
    ));
    server.cluster_ca(&server.wrong).await;
    assert!(!server.start(&server.wrong).await, "it made that itself");
}

/// A value a data key sealed says nothing about the key file, whichever it is.
#[tokio::test]
async fn a_value_of_a_data_key_is_not_judged() {
    use temps_core::data_keys::{DataKey, KeyId, KeyPurpose, KeyRing};
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let with_data_key = EncryptionService::new(&"a".repeat(64)).unwrap();
    let id = KeyId::generate().unwrap();
    let mut ring = KeyRing::default();
    let purpose = KeyPurpose::ProviderCredentials;
    ring.insert(id.clone(), purpose, DataKey::generate().unwrap());
    ring.activate(purpose, id);
    with_data_key.install_data_keys(ring);
    let sealed = with_data_key
        .encrypt_string_in("project_mcp_definitions.config/env", "value")
        .unwrap();
    assert!(sealed.starts_with("tk1:"), "{sealed}");
    // An earlier release takes it for plain, and encrypts it with any key.
    let twice = server.wrong.encrypt_string(&sealed).unwrap();
    server.mcp_server("new", &[sealed]).await;
    server.mcp_server("twice", &[twice]).await;

    let db = server.database.connection_arc();
    let unclear = |opened, tried| {
        let of_config = |values: bool| match values {
            true => vec!["project_mcp_definitions.config".to_string()],
            false => Vec::new(),
        };
        KeyEvidence::Unclear(Unclear {
            opened,
            tried,
            columns: of_config(opened < tried),
            not_judged: of_config(true),
        })
    };
    // The wrong key opens the outside of one of them, which is no proof for it.
    assert_eq!(
        try_installation_key(db.as_ref(), &server.wrong)
            .await
            .unwrap(),
        unclear(0, 0)
    );
    server
        .run("DELETE FROM project_mcp_definitions WHERE slug = 'twice'")
        .await;
    for key in [&server.right, &server.wrong] {
        let evidence = try_installation_key(db.as_ref(), key).await.unwrap();
        assert_eq!(evidence, unclear(0, 0));
    }

    // One value the key file sealed decides beside them.
    let old = server.right.encrypt_string("value").unwrap();
    server.mcp_server("old", &[old]).await;
    assert_eq!(
        try_installation_key(db.as_ref(), &server.wrong)
            .await
            .unwrap(),
        unclear(0, 1)
    );
    assert!(server.start(&server.right).await);
}

/// People store texts of their own that look like one of ours, encrypted or, in a
/// column that takes both, plain. They speak for the key that opens them, and never
/// against one.
#[tokio::test]
async fn a_text_that_looks_like_a_sealed_value_does_not_count_against_the_key() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let texts = ["tk1:", "tk1:x:a note", "enc:v1:", "temps-encrypted-v1:mine"];
    for (n, text) in texts.into_iter().enumerate() {
        server
            .run(&format!(
                "INSERT INTO secrets (project_id, key, value, created_at, updated_at) \
                 SELECT id, 'K{n}', '{}', now(), now() FROM projects",
                server.right.encrypt_string(text).unwrap()
            ))
            .await;
        server
            .run(&format!(
                "INSERT INTO git_providers (name, provider_type, auth_method, auth_config, \
                 webhook_secret, is_active, is_default, created_at, updated_at) \
                 VALUES ('g{n}', 'gitea', 'pat', '{{\"token\":\"{text}\"}}', '{text}', true, \
                 false, now(), now())"
            ))
            .await;
    }
    let db = server.database.connection_arc();
    let evidence = try_installation_key(db.as_ref(), &server.right).await;
    assert_eq!(evidence.unwrap(), KeyEvidence::Opens);
    assert!(!server.start(&server.wrong).await);
    assert!(server.start(&server.right).await);
}

/// A third key sealed most of them, and the first that starts none.
#[tokio::test]
async fn the_second_key_has_to_open_all_as_well() {
    let Some(server) = Server::new().await else {
        return;
    };
    server.project().await;
    let third = EncryptionService::new(&"c".repeat(64)).unwrap();
    for n in 0..5 {
        server.secret(&format!("RIGHT_{n}"), &server.right).await;
    }
    server.secret("THIRD", &third).await;
    assert!(!server.start(&server.wrong).await);
    assert!(!server.start(&server.right).await);
}

/// The original key is taken back on its own, also when more was saved with the
/// wrong one than there was.
#[tokio::test]
async fn the_original_key_is_taken_back() {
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

/// With too many values to remember, the original key is still taken back when it
/// opens all there are, and a person decides when it does not.
#[tokio::test]
async fn too_many_values_to_remember_are_not_taken_for_all() {
    for saved_since in [false, true] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        server
            .run(&format!(
                "INSERT INTO secrets (project_id, key, value, created_at, updated_at) \
                 SELECT p.id, 'K' || n, '{}', now(), now() \
                 FROM projects p, generate_series(1, {}) n",
                server.right.encrypt_string("value").unwrap(),
                REMEMBERED + 1
            ))
            .await;
        assert!(!server.start(&server.wrong).await);
        let doubt = server.doubt().await.expect("it is in doubt");
        assert!(!doubt.remembers_all);
        assert_eq!(doubt.judged_by, serde_json::json!([]));
        if saved_since {
            server.secret("SINCE", &server.wrong).await;
        }
        assert_eq!(server.start(&server.right).await, !saved_since);
    }
}

/// An earlier version noted some of the values. What was saved since cannot be
/// told from them, so a person decides. `temps doctor` reads it before the
/// migration, too.
#[tokio::test]
async fn a_doubt_of_an_earlier_version_is_not_taken_for_all() {
    for saved_since in [false, true] {
        let Some(server) = Server::new().await else {
            return;
        };
        server.project().await;
        server.secret("BEFORE", &server.right).await;
        assert!(!server.start(&server.wrong).await);
        if saved_since {
            for name in ["SINCE_1", "SINCE_2"] {
                server.secret(name, &server.wrong).await;
            }
        }
        let db = server.database.connection_arc();
        let of = |key: Arc<EncryptionService>| {
            let db = db.clone();
            async move { try_installation_key(db.as_ref(), &key).await.unwrap() }
        };
        server
            .run(
                "ALTER TABLE encryption_key_doubts DROP COLUMN remembers_all, \
                 DROP COLUMN not_judged",
            )
            .await;
        let evidence = of(server.right.clone()).await;
        if saved_since {
            assert!(matches!(evidence, KeyEvidence::Unclear(_)), "{evidence:?}");
        } else {
            assert_eq!(evidence, KeyEvidence::Opens);
        }
        assert!(matches!(
            of(server.wrong.clone()).await,
            KeyEvidence::Unclear(_)
        ));
    }
}

/// Of a value's text alone.
#[test]
fn a_token_that_was_never_sealed_is_recognised() {
    let key = EncryptionService::new(&"a".repeat(64)).unwrap();
    for sealed in ["", "token"] {
        let sealed = key.encrypt_string(sealed).unwrap();
        assert_eq!(look(&sealed), Look::Sealed, "{sealed}");
    }
    for plain in [
        "plain",
        "ghp_0123456789abcdefghijABCDEFGHIJ012345",
        "glpat-0123456789abcdefghij",
        &"0123456789abcdef".repeat(4),
        "-----BEGIN PRIVATE KEY-----",
        // Too short for a value of a data key.
        "tk1:k1:c29tZXRoaW5n",
    ] {
        assert_eq!(look(plain), Look::Plain, "{plain}");
    }
    let named = format!("tk1:k1:{}", key.encrypt_string("token").unwrap());
    assert_eq!(look(&named), Look::Other);
}

/// Nobody entered anything. What Temps replaces by itself does not decide while an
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

/// Every name in the list is a column there is.
#[test]
fn the_columns_temps_fills_itself_are_listed_columns() {
    for (table, name, _) in NOT_JUST_ENTERED {
        assert!(
            columns()
                .iter()
                .any(|column| column.table == *table && column.column == *name),
            "{table}.{name}"
        );
    }
}
