// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The credentials of a provider are encrypted in the database, and everything
//! that uses them gets them as they were entered.

use super::test_support::*;
use super::*;
use crate::services::github::GithubAppService;
use crate::services::provider_secrets::ENCRYPTED_PREFIX;
use sea_orm::IntoActiveModel;
use temps_core::{saves::Saves, EncryptionService};
use temps_test_utils::TestDatabase;

struct Server {
    _database: TestDatabase,
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
    manager: Arc<GitProviderManager>,
}

impl Server {
    async fn new() -> Option<Self> {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable, skipping stored credential test: {error:#}");
                return None;
            }
            Err(error) => panic!("stored credential test database failed: {error:#}"),
        };
        let db = database.connection_arc();
        let encryption = Arc::new(EncryptionService::new(&"a".repeat(64)).unwrap());
        let manager = manager(&db, &encryption);
        Some(Self {
            _database: database,
            db,
            encryption,
            manager,
        })
    }

    fn github(&self) -> GithubAppService {
        GithubAppService::new(
            self.db.clone(),
            Arc::new(MockJobQueue),
            self.manager.clone(),
        )
    }

    async fn create(&self, name: &str, method: AuthMethod, is_default: bool) -> i32 {
        self.manager
            .create_provider(
                name.to_string(),
                GitProviderType::GitHub,
                method,
                None,
                None,
                None,
                is_default,
            )
            .await
            .unwrap()
            .id
    }

    async fn stored(&self, id: i32) -> git_providers::Model {
        self.manager.get_provider(id).await.unwrap()
    }

    /// Store an App's credentials as a server with another key would have.
    async fn seal_with_another_key(&self, id: i32) {
        let other = EncryptionService::new(&"b".repeat(64)).unwrap();
        let provider = self.stored(id).await;
        let opened = provider_secrets::open(&self.encryption, &provider.auth_config).unwrap();
        let mut provider = provider.into_active_model();
        provider.auth_config = Set(provider_secrets::seal(&other, &opened).unwrap());
        provider.update(self.db.as_ref()).await.unwrap();
    }
}

fn manager(
    db: &Arc<DatabaseConnection>,
    encryption: &Arc<EncryptionService>,
) -> Arc<GitProviderManager> {
    Arc::new(GitProviderManager::new(
        db.clone(),
        encryption.clone(),
        Arc::new(MockJobQueue) as Arc<dyn JobQueue>,
        create_test_config_service(db.clone()),
        Arc::new(temps_core::NoopAuditLogger),
    ))
}

fn app(app_id: i32) -> AuthMethod {
    AuthMethod::GitHubApp {
        app_id,
        client_id: "client".into(),
        client_secret: "SECRET-client".into(),
        private_key: "SECRET-key".into(),
        webhook_secret: "SECRET-webhook".into(),
    }
}

#[tokio::test]
async fn a_github_app_is_stored_encrypted_and_works() {
    let Some(server) = Server::new().await else {
        return;
    };
    let id = server.create("App", app(42), false).await;
    let stored = server.stored(id).await;
    assert!(!stored.auth_config.to_string().contains("SECRET"));

    // Signing in as the App, webhooks and the repository sync.
    let apps = server.github().get_all_github_apps().await.unwrap();
    let [found] = apps.as_slice() else {
        panic!("one App");
    };
    assert_eq!(found.app_id, 42);
    assert_eq!(found.client_secret, "SECRET-client");
    assert_eq!(found.private_key, "SECRET-key");
    assert_eq!(found.webhook_secret, "SECRET-webhook");
    assert_eq!(
        server
            .manager
            .github_app_credentials(&stored)
            .await
            .unwrap(),
        (42, "SECRET-key".to_string())
    );

    // A ping changes nothing but its time.
    server
        .github()
        .update_ping_received_at(42, chrono::Utc::now())
        .await
        .unwrap();
    let pinged = server.stored(id).await.auth_config;
    assert!(pinged["ping_received_at"].is_string());
    for field in ["client_secret", "private_key", "webhook_secret"] {
        assert_eq!(pinged[field], stored.auth_config[field], "{field}");
    }
    assert_eq!(
        server.github().get_all_github_apps().await.unwrap().len(),
        1
    );
}

/// The time of a ping is in the same document as the credentials.
#[tokio::test]
async fn a_ping_does_not_bring_back_replaced_credentials() {
    let Some(server) = Server::new().await else {
        return;
    };
    let id = server.create("App", app(42), false).await;
    let edit = server.db.begin().await.unwrap();
    let provider = git_providers::Entity::find_by_id(id)
        .lock_exclusive()
        .one(&edit)
        .await
        .unwrap()
        .unwrap();
    let github = server.github();
    let ping =
        tokio::spawn(async move { github.update_ping_received_at(42, chrono::Utc::now()).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!ping.is_finished(), "it waits for the row");
    let mut provider = provider.into_active_model();
    let replaced = serde_json::to_value(AuthMethod::GitHubApp {
        app_id: 42,
        client_id: "client".into(),
        client_secret: "new-client".into(),
        private_key: "new-key".into(),
        webhook_secret: "new-webhook".into(),
    })
    .unwrap();
    provider.auth_config = Set(provider_secrets::seal(&server.encryption, &replaced).unwrap());
    provider.update(&edit).await.unwrap();
    edit.commit().await.unwrap();
    ping.await.unwrap().unwrap();

    let stored = server.stored(id).await;
    assert!(stored.auth_config["ping_received_at"].is_string());
    let (_, private_key) = server
        .manager
        .github_app_credentials(&stored)
        .await
        .unwrap();
    assert_eq!(private_key, "new-key");
}

/// The connection's own token, which was encrypted before, too.
#[tokio::test]
async fn a_stored_installation_token_is_used_decrypted() {
    let Some(server) = Server::new().await else {
        return;
    };
    let id = server.create("App", app(42), false).await;
    let mut connection = connection_fixture(11, None);
    connection.provider_id = id;
    connection.installation_id = Some("7".to_string());
    connection.access_token = Some(server.encryption.encrypt_string("ghs_token").unwrap());
    connection.token_expires_at = Some(chrono::Utc::now() + chrono::Duration::minutes(30));
    git_provider_connections::Entity::insert(connection.into_active_model().reset_all())
        .exec(server.db.as_ref())
        .await
        .unwrap();

    let (_, _, token) = server
        .github()
        .get_installation_token_client(11)
        .await
        .unwrap();
    assert_eq!(token, "ghs_token");
}

#[tokio::test]
async fn credentials_of_another_key_hide_no_other_app_and_can_be_entered_again() {
    let Some(server) = Server::new().await else {
        return;
    };
    let good = server.create("Good", app(1), false).await;
    let lost = server.create("Lost", app(2), false).await;
    server.seal_with_another_key(lost).await;

    // Both are listed, and only the one that works is used.
    let listed = server.manager.get_github_app_providers().await.unwrap();
    assert_eq!(listed.len(), 2);
    let usable = server.github().get_all_github_apps().await.unwrap();
    assert_eq!(usable.len(), 1);
    assert_eq!(usable[0].provider_id, good);
    let found = server.manager.get_github_app_provider_by_app_id(2).await;
    assert_eq!(found.unwrap().id, lost);
    assert!(server.manager.get_provider_service(lost).await.is_err());

    // Some of them is not enough: the others would be stored as empty.
    let before = server.stored(lost).await.auth_config;
    let partly = ProviderCredentialsUpdate {
        private_key: Some("new-key".into()),
        ..Default::default()
    };
    let error = server
        .manager
        .update_provider_credentials(lost, partly.clone())
        .await
        .err()
        .expect("it is refused");
    assert!(
        matches!(&error, GitProviderManagerError::InvalidCredentials { provider_id, reason, .. }
            if *provider_id == lost
                && reason.contains("client_secret, webhook_secret")
                && !reason.contains("private_key")),
        "{error}"
    );
    assert_eq!(server.stored(lost).await.auth_config, before);

    server
        .manager
        .update_provider_credentials(
            lost,
            ProviderCredentialsUpdate {
                client_secret: Some("new-client".into()),
                webhook_secret: Some("new-webhook".into()),
                ..partly
            },
        )
        .await
        .unwrap();
    assert_eq!(
        server.github().get_all_github_apps().await.unwrap().len(),
        2
    );
}

/// With an encryption_key file that opens none of the stored secrets, what is
/// entered would be lost once the right one is back.
#[tokio::test]
async fn a_key_in_doubt_takes_no_credentials_and_the_default_stays() {
    let Some(server) = Server::new().await else {
        return;
    };
    let token = |token: &str| AuthMethod::PersonalAccessToken {
        token: token.into(),
    };
    let first = server.create("First", token("SECRET-first"), true).await;
    server.encryption.set_saves(Saves::OnlyMadeByTemps);
    let refused = server
        .manager
        .create_provider(
            "Second".to_string(),
            GitProviderType::GitHub,
            token("SECRET-second"),
            None,
            None,
            None,
            true,
        )
        .await;
    assert!(refused.is_err());
    let default = server.manager.get_default_provider().await.unwrap();
    assert_eq!(default.map(|provider| provider.id), Some(first));
    let stored = server.stored(first).await.auth_config;
    assert!(stored["token"]
        .as_str()
        .unwrap()
        .starts_with(ENCRYPTED_PREFIX));
}

#[tokio::test]
async fn the_default_stays_when_the_new_one_cannot_be_stored() {
    use sea_orm::ConnectionTrait;
    let Some(server) = Server::new().await else {
        return;
    };
    let first = server.create("First", app(1), true).await;
    server
        .db
        .execute_unprepared(
            "ALTER TABLE git_providers ADD CONSTRAINT reject_test_provider \
             CHECK (name <> 'Second') NOT VALID",
        )
        .await
        .unwrap();
    let default = || async {
        let provider = server.manager.get_default_provider().await.unwrap();
        provider.map(|provider| provider.id)
    };
    let refused = server
        .manager
        .create_provider(
            "Second".to_string(),
            GitProviderType::GitHub,
            app(2),
            None,
            None,
            None,
            true,
        )
        .await;
    assert!(matches!(
        refused,
        Err(GitProviderManagerError::DatabaseError(_))
    ));
    assert_eq!(default().await, Some(first));

    let third = server.create("Third", app(3), true).await;
    assert_eq!(default().await, Some(third));
    assert!(!server.stored(first).await.is_default);
}

/// Until the start-up job has encrypted them.
#[tokio::test]
async fn credentials_an_earlier_release_stored_still_work() {
    let Some(server) = Server::new().await else {
        return;
    };
    let id = server.create("App", app(42), false).await;
    let mut provider = server.stored(id).await.into_active_model();
    provider.auth_config = Set(serde_json::to_value(app(42)).unwrap());
    let provider = provider.update(server.db.as_ref()).await.unwrap();
    let credentials = server.manager.github_app_credentials(&provider).await;
    assert_eq!(credentials.unwrap(), (42, "SECRET-key".to_string()));
    let apps = server.github().get_all_github_apps().await.unwrap();
    assert_eq!(apps[0].webhook_secret, "SECRET-webhook");
}
