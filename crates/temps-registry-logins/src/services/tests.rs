// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, EntityTrait, TransactionTrait,
};
use temps_config::DockerRegistrySettings;
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_core::pagination::PageQuery;
use temps_entities::{projects, registry_logins};

use super::*;
use crate::check::{CheckResult, CheckStatus, LoginChecker, LoginToCheck};
use crate::error::RegistryLoginError;
use crate::test_support::{
    config, database, database_before_the_first_start, encryption, logins, logins_with, new_login,
    project, start_with, ScriptedChecker,
};

async fn user_of(logins: &RegistryLoginService, project_id: i32, image: &str) -> Option<String> {
    logins
        .credentials_for(project_id, image)
        .await
        .unwrap()
        .map(|credentials| credentials.username)
}

fn named(registry: &str, username: &str, project_ids: Option<Vec<i32>>) -> NewRegistryLogin {
    NewRegistryLogin {
        username: username.to_string(),
        ..new_login(registry, project_ids)
    }
}

/// What the previous release, or an older API client, writes.
async fn write_settings(db: &Arc<DatabaseConnection>, settings: DockerRegistrySettings) {
    config(db.clone())
        .update_docker_registry_settings(|stored| *stored = settings)
        .await
        .unwrap();
}

/// As JSON, to compare it whole.
fn json(settings: &DockerRegistrySettings) -> serde_json::Value {
    serde_json::to_value(settings).unwrap()
}

fn refused() -> CheckResult {
    CheckResult::because(CheckStatus::Rejected, "refused")
}

async fn settings(db: &Arc<DatabaseConnection>) -> DockerRegistrySettings {
    config(db.clone())
        .get_docker_registry_settings_in(db.as_ref())
        .await
        .unwrap()
}

fn old_login(url: &str, password: &str) -> DockerRegistrySettings {
    DockerRegistrySettings {
        enabled: true,
        registry_url: Some(url.to_string()),
        username: Some("old".to_string()),
        password: Some(password.to_string()),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_image_is_pulled_with_the_login_for_its_registry_and_project() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let own = project(&db, "own").await;
    let other = project(&db, "other").await;
    logins
        .create(named("registry.example.com", "everyone", None))
        .await
        .unwrap();
    logins
        .create(named("registry.example.com", "own", Some(vec![own])))
        .await
        .unwrap();
    logins
        .create(named("docker.io", "hub", Some(vec![own])))
        .await
        .unwrap();

    let image = "Registry.Example.com/team/app:1";
    assert_eq!(user_of(&logins, own, image).await.unwrap(), "own");
    assert_eq!(user_of(&logins, other, image).await.unwrap(), "everyone");
    assert_eq!(user_of(&logins, own, "nginx").await.unwrap(), "hub");
    assert_eq!(user_of(&logins, other, "nginx").await, None);
    for elsewhere in [
        "registry.example.com.evil.test/team/app:1",
        "registry.example.com:5000/team/app:1",
        "example.com/team/app:1",
        "evil.test/registry.example.com/app:1",
    ] {
        assert_eq!(user_of(&logins, own, elsewhere).await, None, "{elsewhere}");
    }
}

/// A build may pull from any registry, so it is given one login for each: the
/// project's own before the one for every project.
#[tokio::test]
async fn a_build_gets_one_login_per_registry() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let (one, two) = (project(&db, "one").await, project(&db, "two").await);
    let logins = logins(db);
    for (registry, username, projects) in [
        ("registry.example.com", "everyone", None),
        ("registry.example.com", "only-one", Some(vec![one])),
        ("docker.io", "hub", None),
        ("other.example.com", "only-two", Some(vec![two])),
    ] {
        logins
            .create(named(registry, username, projects))
            .await
            .unwrap();
    }
    let off = logins
        .create(named("off.example.com", "off", None))
        .await
        .unwrap();
    let change = RegistryLoginChange {
        enabled: Some(false),
        ..Default::default()
    };
    logins.update(off.id(), change).await.unwrap();

    for (project_id, expected) in [
        (one, ["hub", "only-one"].as_slice()),
        (two, &["everyone", "hub", "only-two"]),
        (two + 100, &["everyone", "hub"]),
    ] {
        let mut users: Vec<String> = logins
            .credentials_for_project(project_id)
            .await
            .unwrap()
            .into_iter()
            .map(|login| login.username)
            .collect();
        users.sort();
        assert_eq!(users, expected);
    }
}

#[tokio::test]
async fn the_password_is_stored_encrypted_and_never_shown() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let login = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap();
    assert!(!format!("{login:?}").contains("s3cret-one"));
    let row = registry_logins::Entity::find_by_id(login.id())
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(!row.password_encrypted.contains("s3cret-one"));
    let credentials = logins
        .credentials_for(1, "registry.example.com/a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(credentials.password.expose(), "s3cret-one");
    assert!(!format!("{credentials:?}").contains("s3cret-one"));
    // Only the one login that comes from the settings has a copy there.
    assert_eq!(
        json(&settings(&db).await),
        json(&DockerRegistrySettings::default())
    );
}

#[tokio::test]
async fn a_disabled_login_is_not_used() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let login = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap();
    logins
        .update(
            login.id(),
            RegistryLoginChange {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(user_of(&logins, 1, "registry.example.com/a").await, None);
}

/// Deleting the last project of a limited login must not give it to all.
#[tokio::test]
async fn a_login_whose_projects_are_gone_serves_nobody() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let own = project(&db, "own").await;
    let other = project(&db, "other").await;
    let login = logins
        .create(new_login("registry.example.com", Some(vec![own])))
        .await
        .unwrap();
    projects::Entity::delete_by_id(own)
        .exec(db.as_ref())
        .await
        .unwrap();
    assert_eq!(
        user_of(&logins, other, "registry.example.com/a").await,
        None
    );
    // Nor does an unrelated change.
    let (_, after) = logins
        .update(
            login.id(),
            RegistryLoginChange {
                name: Some("renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(after.project_ids, Some(vec![]));
    assert_eq!(
        user_of(&logins, other, "registry.example.com/a").await,
        None
    );
}

#[tokio::test]
async fn a_registry_has_one_login_per_project() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let own = project(&db, "own").await;
    for projects in [None, Some(vec![own])] {
        logins
            .create(new_login("registry.example.com", projects))
            .await
            .unwrap();
    }
    assert!(matches!(
        logins
            .create(new_login("https://REGISTRY.example.com/v2/", None))
            .await,
        Err(RegistryLoginError::RegistryTaken { .. })
    ));
    assert!(matches!(
        logins
            .create(new_login("registry.example.com", Some(vec![own])))
            .await,
        Err(RegistryLoginError::ProjectTaken { .. })
    ));
    let (stored, total) = logins.list(PageQuery::default()).await.unwrap();
    assert_eq!((stored.len(), total), (2, 2), "a refused login left a row");
}

#[tokio::test]
async fn invalid_logins_are_refused_with_the_reason() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let refused = |new: NewRegistryLogin| {
        let logins = logins.clone();
        async move { logins.create(new).await.unwrap_err().to_string() }
    };
    let base = || new_login("registry.example.com", None);
    assert!(refused(new_login("registry.example.com/team", None))
        .await
        .contains("more than a host"));
    assert!(refused(NewRegistryLogin {
        username: " ".into(),
        ..base()
    })
    .await
    .contains("username"));
    assert!(refused(NewRegistryLogin {
        password: "".into(),
        ..base()
    })
    .await
    .contains("password"));
    assert!(refused(new_login("registry.example.com", Some(vec![])))
        .await
        .contains("at least one project"));
    assert!(refused(new_login("registry.example.com", Some(vec![4242])))
        .await
        .contains("4242"));
}

/// Otherwise whoever may edit a login could read its password by pointing it
/// at a registry of their own.
#[tokio::test]
async fn a_login_moves_to_another_registry_only_with_its_password() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let login = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap();
    for registry in ["evil.test", "http://registry.example.com"] {
        let moved = RegistryLoginChange {
            registry: Some(registry.to_string()),
            ..Default::default()
        };
        assert!(matches!(
            logins.update(login.id(), moved).await,
            Err(RegistryLoginError::PasswordNeeded { .. })
        ));
    }
    let moved = RegistryLoginChange {
        registry: Some("other.example.com".to_string()),
        password: Some("s3cret-two".into()),
        ..Default::default()
    };
    let (before, after) = logins.update(login.id(), moved).await.unwrap();
    assert_eq!(before.row().registry, "registry.example.com");
    assert_eq!(after.row().registry, "other.example.com");
    assert_eq!(user_of(&logins, 1, "registry.example.com/a").await, None);
}

#[tokio::test]
async fn a_change_based_on_an_older_revision_is_refused() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let login = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap();
    let rename = |name: &str| RegistryLoginChange {
        name: Some(name.to_string()),
        expected_revision: Some(1),
        ..Default::default()
    };
    logins.update(login.id(), rename("first")).await.unwrap();
    assert!(matches!(
        logins.update(login.id(), rename("second")).await,
        Err(RegistryLoginError::StaleWrite {
            expected_revision: 1,
            ..
        })
    ));
    assert_eq!(logins.get(login.id()).await.unwrap().row().name, "first");
}

#[tokio::test]
async fn deleting_a_login_leaves_the_others() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let own = project(&db, "own").await;
    let everyone = logins
        .create(named("registry.example.com", "everyone", None))
        .await
        .unwrap();
    let limited = logins
        .create(named("registry.example.com", "own", Some(vec![own])))
        .await
        .unwrap();
    logins.delete(limited.id()).await.unwrap();
    assert!(matches!(
        logins.delete(limited.id()).await,
        Err(RegistryLoginError::NotFound { login_id }) if login_id == limited.id()
    ));
    assert_eq!(logins.get(everyone.id()).await.unwrap().id(), everyone.id());
    assert_eq!(
        user_of(&logins, own, "registry.example.com/a")
            .await
            .unwrap(),
        "everyone"
    );
}

// ---------------------------------------------------------------------------
// The login of the settings document
// ---------------------------------------------------------------------------

/// Starting from what the previous release stored: the login keeps pulling,
/// is encrypted, and its old copy stays for going back.
#[tokio::test]
async fn the_login_of_the_settings_is_taken_over_once() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let old = old_login("https://Registry.example.com/v2/", "old-pass");
    write_settings(&db, old.clone()).await;
    let logins = logins(db.clone());

    for _ in 0..2 {
        let credentials = logins
            .credentials_for(7, "registry.example.com/team/app")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(credentials.username, "old");
        assert_eq!(credentials.password.expose(), "old-pass");
    }
    let (stored, total) = logins.list(PageQuery::default()).await.unwrap();
    assert_eq!(total, 1);
    assert!(stored[0].row().from_settings);
    assert!(!stored[0].row().password_encrypted.contains("old-pass"));
    assert_eq!(stored[0].row().revision, 1);
    assert_eq!(
        json(&settings(&db).await),
        json(&old),
        "the previous release reads this"
    );
}

/// The console always said that an empty address means Docker Hub.
#[tokio::test]
async fn a_settings_login_without_an_address_is_for_docker_hub() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    write_settings(
        &db,
        DockerRegistrySettings {
            registry_url: None,
            ..old_login("", "old-pass")
        },
    )
    .await;
    let logins = logins(db);
    assert_eq!(
        user_of(&logins, 1, "example/private:1").await.unwrap(),
        "old"
    );
}

/// An API client that knows only `PUT /settings` keeps working, and so does a
/// password changed while the previous release was running again.
#[tokio::test]
async fn a_login_changed_in_the_settings_is_followed() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    write_settings(&db, old_login("registry.example.com", "first")).await;
    logins.follow_settings().await;
    write_settings(&db, old_login("other.example.com", "second")).await;

    assert_eq!(user_of(&logins, 1, "registry.example.com/a").await, None);
    let credentials = logins
        .credentials_for(1, "other.example.com/a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(credentials.password.expose(), "second");

    let off = DockerRegistrySettings {
        enabled: false,
        ..old_login("other.example.com", "second")
    };
    write_settings(&db, off).await;
    assert_eq!(user_of(&logins, 1, "other.example.com/a").await, None);
    let (stored, _) = logins.list(PageQuery::default()).await.unwrap();
    assert_eq!(stored.len(), 1, "turning it off does not delete it");

    write_settings(&db, DockerRegistrySettings::default()).await;
    let (stored, _) = logins.list(PageQuery::default()).await.unwrap();
    assert!(stored.is_empty(), "removing it there removes it here");
}

#[tokio::test]
async fn a_change_to_that_login_reaches_the_copy() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let mut old = old_login("https://registry.example.com", "first");
    old.ca_certificate = Some("ca".to_string());
    write_settings(&db, old).await;
    let id = logins.list(PageQuery::default()).await.unwrap().0[0].id();
    // A login of its own, which the settings must not touch.
    logins
        .create(new_login("other.example.com", None))
        .await
        .unwrap();

    let change = RegistryLoginChange {
        username: Some("new".to_string()),
        password: Some("second".into()),
        ..Default::default()
    };
    logins.update(id, change).await.unwrap();
    let copy = settings(&db).await;
    assert_eq!(copy.username.as_deref(), Some("new"));
    assert_eq!(copy.password.as_deref(), Some("second"));
    assert_eq!(copy.ca_certificate.as_deref(), Some("ca"));
    assert_eq!(
        logins.get(id).await.unwrap().row().revision,
        2,
        "the row does not follow its own write"
    );

    logins.delete(id).await.unwrap();
    assert_eq!(
        json(&settings(&db).await),
        json(&DockerRegistrySettings::default())
    );
    let (stored, _) = logins.list(PageQuery::default()).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].row().registry, "other.example.com");
}

/// The settings are saved between a change reading the login and writing its
/// copy.
#[tokio::test]
async fn a_change_does_not_pair_a_login_with_a_newer_password_of_the_settings() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    write_settings(&db, old_login("registry.example.com", "first")).await;
    let before = logins.list(PageQuery::default()).await.unwrap().0[0]
        .row()
        .clone();
    let newer = old_login("other.example.com", "second");
    write_settings(&db, newer.clone()).await;

    let txn = db.begin().await.unwrap();
    let kept = logins
        .write_settings_copy(&txn, &before, &before, None)
        .await;
    assert!(
        matches!(kept, Err(RegistryLoginError::SettingsDiffer { login_id }) if login_id == before.id),
        "{kept:?}"
    );
    txn.commit().await.unwrap();
    assert_eq!(json(&settings(&db).await), json(&newer));

    // With its password the whole login is replaced, so nothing is mixed.
    let txn = db.begin().await.unwrap();
    logins
        .write_settings_copy(&txn, &before, &before, Some("third"))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let copy = settings(&db).await;
    assert_eq!(
        copy.registry_url.as_deref(),
        Some("https://registry.example.com")
    );
    assert_eq!(copy.password.as_deref(), Some("third"));
}

/// Taking the settings over needs no second connection while it holds one.
#[tokio::test]
async fn the_settings_are_followed_on_a_single_connection() {
    let Some(database) = database().await else {
        return;
    };
    write_settings(
        &database.connection_arc(),
        old_login("registry.example.com", "first"),
    )
    .await;
    let mut options = ConnectOptions::new(&database.database_url);
    options.max_connections(1);
    let single = Arc::new(Database::connect(options).await.unwrap());
    let logins = logins(single);
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        logins.try_follow_settings(),
    )
    .await
    .expect("waits for a second connection")
    .unwrap();
    assert_eq!(
        user_of(&logins, 1, "registry.example.com/a")
            .await
            .as_deref(),
        Some("old")
    );
}

/// A new password must not outlive the project limit it came with: the copy
/// would bring it back into a login that still serves every project.
#[tokio::test]
async fn a_change_that_fails_leaves_the_copy_alone() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    let only = project(&db, "only").await;
    write_settings(&db, old_login("registry.example.com", "first")).await;
    let id = logins.list(PageQuery::default()).await.unwrap().0[0].id();
    // Everything is written, and the commit fails.
    db.execute_unprepared(
        "CREATE FUNCTION refuse_commit() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$; \
         CREATE CONSTRAINT TRIGGER refuse_commit AFTER UPDATE ON registry_logins \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse_commit()",
    )
    .await
    .unwrap();

    let change = RegistryLoginChange {
        password: Some("second".into()),
        project_ids: Some(Some(vec![only])),
        ..Default::default()
    };
    assert!(logins.update(id, change).await.is_err());

    assert_eq!(settings(&db).await.password.as_deref(), Some("first"));
    let login = logins.get(id).await.unwrap();
    assert_eq!(login.project_ids, None);
    assert_eq!(logins.password_of(login.row()).unwrap(), "first");
}

/// The settings move to a registry that has a login already: the login they
/// held before stops pulling, and takes its place again when they allow it.
#[tokio::test]
async fn a_settings_login_that_cannot_move_is_turned_off() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    write_settings(&db, old_login("registry.example.com", "first")).await;
    logins.try_follow_settings().await.unwrap();
    let mine = logins
        .create(named("other.example.com", "mine", None))
        .await
        .unwrap();
    write_settings(&db, old_login("other.example.com", "second")).await;

    for _ in 0..2 {
        logins.try_follow_settings().await.unwrap();
        assert_eq!(user_of(&logins, 1, "registry.example.com/a").await, None);
        assert_eq!(
            user_of(&logins, 1, "other.example.com/a").await.unwrap(),
            "mine"
        );
    }
    let (stored, total) = logins.list(PageQuery::default()).await.unwrap();
    assert_eq!(total, 2);
    let off = stored.iter().find(|login| login.row().from_settings);
    let off = off.unwrap().row();
    assert_eq!((off.enabled, off.revision), (false, 2), "turned off once");
    let detail = off.check_detail.as_deref().unwrap();
    assert!(detail.contains("other.example.com"), "{detail}");

    logins.delete(mine.id()).await.unwrap();
    let credentials = logins
        .credentials_for(1, "other.example.com/a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(credentials.password.expose(), "second");
}

/// A section that does not decode is not a login that was removed.
#[tokio::test]
async fn unreadable_settings_remove_nothing() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    write_settings(&db, old_login("registry.example.com", "first")).await;
    logins.follow_settings().await;
    db.execute_unprepared(
        "UPDATE settings SET data = jsonb_set(data::jsonb, '{docker_registry}', '7')",
    )
    .await
    .unwrap();
    assert!(logins.try_follow_settings().await.is_err());
    assert_eq!(
        user_of(&logins, 1, "registry.example.com/a").await.unwrap(),
        "old"
    );
}

/// The wrong key file, and then the right one back. Images are pulled with the
/// login meanwhile, and nothing is encrypted with the wrong key.
#[tokio::test]
async fn the_login_of_the_settings_is_used_as_it_is_while_the_key_does_not_fit() {
    let Some(database) = database_before_the_first_start().await else {
        return;
    };
    let db = database.connection_arc();
    let sealed = encryption().encrypt_string("saved").unwrap();
    database
        .execute_sql(&format!(
            "INSERT INTO s3_sources (name, bucket_name, access_key_id, secret_key, region, \
             bucket_path, created_at, updated_at) \
             VALUES ('s', 'b', '{sealed}', '{sealed}', 'r', '/', now(), now())"
        ))
        .await
        .unwrap();
    let old = old_login("registry.example.com", "old-pass");
    write_settings(&db, old.clone()).await;

    let wrong = Arc::new(temps_core::EncryptionService::new(&"1".repeat(64)).unwrap());
    start_with(&database, wrong.clone()).await;
    let logins = logins_with(db.clone(), wrong);
    let found = logins.credentials_for(1, "registry.example.com/a").await;
    assert_eq!(found.unwrap().unwrap().password.expose(), "old-pass");
    assert_eq!(user_of(&logins, 1, "other.example.com/a").await, None);
    let for_build = logins.credentials_for_project(1).await.unwrap();
    assert_eq!(for_build.len(), 1);
    assert_eq!(for_build[0].password.expose(), "old-pass");
    let stored = registry_logins::Entity::find().all(db.as_ref()).await;
    assert_eq!(stored.unwrap(), []);
    assert_eq!(json(&settings(&db).await), json(&old));

    // Turned off there, it is not used here either.
    let off = DockerRegistrySettings {
        enabled: false,
        ..old.clone()
    };
    write_settings(&db, off).await;
    assert_eq!(user_of(&logins, 1, "registry.example.com/a").await, None);
    assert!(logins.credentials_for_project(1).await.unwrap().is_empty());
    write_settings(&db, old).await;

    start_with(&database, encryption()).await;
    let logins = self::logins(db.clone());
    let found = logins.credentials_for(1, "registry.example.com/a").await;
    let found = found.unwrap().unwrap();
    assert_eq!(found.password.expose(), "old-pass");
    assert_ne!(found.login_id, 0, "it is stored encrypted now");
}

/// The login of the settings serves one project only. That holds while it is
/// used as it stands in the settings, too.
#[tokio::test]
async fn a_waiting_settings_login_serves_only_its_projects() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let own = project(&db, "own").await;
    let other = project(&db, "other").await;
    write_settings(&db, old_login("registry.example.com", "old-pass")).await;
    let logins = self::logins(db.clone());
    assert_eq!(
        user_of(&logins, other, "registry.example.com/a")
            .await
            .as_deref(),
        Some("old")
    );
    for sql in [
        "UPDATE registry_logins SET all_projects = false".to_string(),
        format!(
            "INSERT INTO registry_login_projects (registry_login_id, project_id, registry) \
             SELECT id, {own}, registry FROM registry_logins"
        ),
    ] {
        database.execute_sql(&sql).await.unwrap();
    }

    // Another file than the recorded one: the row does not open.
    let wrong = Arc::new(temps_core::EncryptionService::new(&"1".repeat(64)).unwrap());
    let logins = logins_with(db.clone(), wrong);
    let found = logins.credentials_for(own, "registry.example.com/a").await;
    assert_eq!(found.unwrap().unwrap().password.expose(), "old-pass");
    assert_eq!(logins.credentials_for_project(own).await.unwrap().len(), 1);
    assert_eq!(
        user_of(&logins, other, "registry.example.com/a").await,
        None
    );
    assert!(logins
        .credentials_for_project(other)
        .await
        .unwrap()
        .is_empty());
}

/// Someone made a login for the same registry on purpose.
#[tokio::test]
async fn the_settings_do_not_replace_a_login_made_on_purpose() {
    let Some(database) = database().await else {
        return;
    };
    let db = database.connection_arc();
    let logins = logins(db.clone());
    logins
        .create(named("registry.example.com", "mine", None))
        .await
        .unwrap();
    write_settings(&db, old_login("registry.example.com", "old-pass")).await;
    logins.try_follow_settings().await.unwrap();
    assert_eq!(
        user_of(&logins, 1, "registry.example.com/a").await.unwrap(),
        "mine"
    );
}

// ---------------------------------------------------------------------------
// The periodic check
// ---------------------------------------------------------------------------

/// Sends an episode once, like the real service.
#[derive(Default)]
struct Episodes {
    open: Mutex<Vec<String>>,
    sent: Mutex<Vec<NotificationData>>,
}

impl Episodes {
    fn titles(&self) -> Vec<String> {
        let sent = self.sent.lock().unwrap();
        sent.iter().map(|sent| sent.title.clone()).collect()
    }
}

#[async_trait]
impl NotificationService for Episodes {
    async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification(&self, data: NotificationData) -> Result<(), NotificationError> {
        self.sent.lock().unwrap().push(data);
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }

    async fn open_episode(
        &self,
        key: &str,
        data: NotificationData,
    ) -> Result<bool, NotificationError> {
        let mut open = self.open.lock().unwrap();
        if open.iter().any(|known| known == key) {
            return Ok(false);
        }
        open.push(key.to_string());
        self.sent.lock().unwrap().push(data);
        Ok(true)
    }

    async fn close_episode(&self, key: &str) -> Result<(), NotificationError> {
        self.open.lock().unwrap().retain(|known| known != key);
        Ok(())
    }
}

#[tokio::test]
async fn a_login_that_stops_working_is_announced_once() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let login = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap();
    let checker = ScriptedChecker::new(vec![
        CheckResult::working(),
        refused(),
        refused(),
        CheckResult::because(CheckStatus::Unreachable, "no answer"),
        refused(),
        CheckResult::working(),
        refused(),
    ]);
    let episodes = Arc::new(Episodes::default());
    let watch = RegistryLoginWatch::new(logins.clone(), checker.clone(), Some(episodes.clone()));
    let mut announced = Vec::new();
    for _ in 0..7 {
        watch.check_all(Utc::now()).await.unwrap();
        announced.push(episodes.titles().len());
    }
    assert_eq!(announced, [0, 1, 1, 1, 1, 1, 2]);
    assert_eq!(
        checker.asked.lock().unwrap()[0],
        ("registry.example.com".to_string(), "s3cret-one".to_string())
    );
    let sent = format!("{:?}", episodes.sent.lock().unwrap());
    assert!(!sent.contains("s3cret-one"));
    let row = logins.get(login.id()).await.unwrap().row().clone();
    assert_eq!(row.check_status, CheckStatus::Rejected.as_str());
    assert!(row.checked_at.is_some());
    assert_eq!(row.revision, 1, "a check is not a change");
}

#[tokio::test]
async fn an_expiry_is_announced_a_week_ahead_and_when_it_passes() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let now = Utc::now();
    logins
        .create(NewRegistryLogin {
            expires_at: Some(now + Duration::days(10)),
            ..new_login("registry.example.com", None)
        })
        .await
        .unwrap();
    let checker = ScriptedChecker::new(vec![CheckResult::working(); 5]);
    let episodes = Arc::new(Episodes::default());
    let watch = RegistryLoginWatch::new(logins, checker, Some(episodes.clone()));
    let mut announced = Vec::new();
    for day in [0, 4, 5, 11, 12] {
        watch.check_all(now + Duration::days(day)).await.unwrap();
        announced.push(episodes.titles().len());
    }
    assert_eq!(announced, [0, 1, 1, 2, 2]);
    assert!(episodes.titles()[0].contains("expires on"));
    assert!(episodes.titles()[1].contains("expired"));
}

/// The answer to an old password says nothing about the new one.
#[tokio::test]
async fn a_late_answer_does_not_describe_a_changed_login() {
    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let old = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap();
    let change = RegistryLoginChange {
        password: Some("s3cret-two".into()),
        ..Default::default()
    };
    logins.update(old.id(), change).await.unwrap();
    assert!(!logins.record_check(&old, &refused()).await.unwrap());
    assert_eq!(
        logins.get(old.id()).await.unwrap().row().check_status,
        CheckStatus::Unchecked.as_str()
    );
}

/// The password is replaced while the registry is still answering about the
/// old one.
#[tokio::test]
async fn a_late_answer_announces_nothing() {
    struct ReplacedMeanwhile(Arc<RegistryLoginService>, i32);
    #[async_trait]
    impl LoginChecker for ReplacedMeanwhile {
        async fn check(&self, _: LoginToCheck<'_>) -> CheckResult {
            let change = RegistryLoginChange {
                password: Some("s3cret-two".into()),
                ..Default::default()
            };
            self.0.update(self.1, change).await.unwrap();
            refused()
        }
    }

    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let id = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap()
        .id();
    let episodes = Arc::new(Episodes::default());
    let checker = Arc::new(ReplacedMeanwhile(logins.clone(), id));
    let watch = RegistryLoginWatch::new(logins, checker, Some(episodes.clone()));

    let checked = watch.check_now(id).await.unwrap();

    assert_eq!(checked.row().check_status, CheckStatus::Unchecked.as_str());
    assert!(episodes.titles().is_empty());
}

/// A page of logins takes a while to check; what changed meanwhile counts.
#[tokio::test]
async fn a_login_changed_while_the_others_are_checked_is_not_announced_as_it_was() {
    /// Renews the second login, turns the third off and deletes the fourth
    /// while the first is checked.
    struct ChangesTheOthers(Arc<RegistryLoginService>, [i32; 3], Mutex<Vec<String>>);
    #[async_trait]
    impl LoginChecker for ChangesTheOthers {
        async fn check(&self, login: LoginToCheck<'_>) -> CheckResult {
            self.2.lock().unwrap().push(login.registry.to_string());
            if login.registry == "a.example.com" {
                let [renewed, off, deleted] = self.1;
                let renew = RegistryLoginChange {
                    expires_at: Some(Some(Utc::now() + Duration::days(90))),
                    ..Default::default()
                };
                self.0.update(renewed, renew).await.unwrap();
                let turn_off = RegistryLoginChange {
                    enabled: Some(false),
                    ..Default::default()
                };
                self.0.update(off, turn_off).await.unwrap();
                self.0.delete(deleted).await.unwrap();
            }
            CheckResult::working()
        }
    }

    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let mut ids = Vec::new();
    for (host, days) in [("a", 90), ("b", 1), ("c", 1), ("d", -1)] {
        let login = logins
            .create(NewRegistryLogin {
                expires_at: Some(Utc::now() + Duration::days(days)),
                ..new_login(&format!("{host}.example.com"), None)
            })
            .await
            .unwrap();
        ids.push(login.id());
    }
    let episodes = Arc::new(Episodes::default());
    let checker = Arc::new(ChangesTheOthers(
        logins.clone(),
        [ids[1], ids[2], ids[3]],
        Mutex::default(),
    ));
    let watch = RegistryLoginWatch::new(logins, checker.clone(), Some(episodes.clone()));

    watch.check_all(Utc::now()).await.unwrap();

    assert_eq!(episodes.titles(), Vec::<String>::new());
    assert_eq!(
        *checker.2.lock().unwrap(),
        ["a.example.com", "b.example.com"]
    );
}

/// What is announced last is what was stored last, also when the warning
/// about an older answer takes its time.
#[tokio::test]
async fn two_checks_at_once_announce_what_they_store() {
    /// Holds the first warning back until told, or for as long as a check
    /// that does not wait for it would need.
    #[derive(Default)]
    struct SlowToWarn {
        episodes: Episodes,
        warning: tokio::sync::Notify,
    }
    #[async_trait]
    impl NotificationService for SlowToWarn {
        async fn send_email(&self, _: EmailMessage) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn send_notification(&self, _: NotificationData) -> Result<(), NotificationError> {
            Ok(())
        }
        async fn is_configured(&self) -> Result<bool, NotificationError> {
            Ok(true)
        }
        async fn open_episode(
            &self,
            key: &str,
            data: NotificationData,
        ) -> Result<bool, NotificationError> {
            self.warning.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            self.episodes.open_episode(key, data).await
        }
        async fn close_episode(&self, key: &str) -> Result<(), NotificationError> {
            self.episodes.close_episode(key).await
        }
    }

    let Some(database) = database().await else {
        return;
    };
    let logins = logins(database.connection_arc());
    let id = logins
        .create(new_login("registry.example.com", None))
        .await
        .unwrap()
        .id();
    let notifications = Arc::new(SlowToWarn::default());
    let checker = ScriptedChecker::new(vec![refused(), CheckResult::working()]);
    let watch = Arc::new(RegistryLoginWatch::new(
        logins.clone(),
        checker,
        Some(notifications.clone()),
    ));

    let first = tokio::spawn({
        let watch = watch.clone();
        async move { watch.check_now(id).await }
    });
    notifications.warning.notified().await;
    watch.check_now(id).await.unwrap();
    first.await.unwrap().unwrap();

    assert_eq!(
        logins.get(id).await.unwrap().row().check_status,
        CheckStatus::Working.as_str()
    );
    assert!(notifications.episodes.open.lock().unwrap().is_empty());
}
