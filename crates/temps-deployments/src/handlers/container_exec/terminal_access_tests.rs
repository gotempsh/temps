// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An open terminal when its caller loses access, through the public router
//! and a worker that echoes what it is sent. The client never asks anything:
//! the server ends the terminal on its own.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, Set};
use temps_auth::{AuthContext, Permission, Role};
use temps_entities::{api_keys, environments, roles, user_roles, users, TeamRole};
use temps_host_policy::LocalHostPolicy;
use tokio_tungstenite::tungstenite::Message;

use super::terminal_tests::ControlPlane;

type Terminal =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A worker whose shells echo, and how many of them are connected.
async fn echoing_worker() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let connected = Arc::new(AtomicUsize::new(0));
    let count = connected.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let mut shell = tokio_tungstenite::accept_async(socket)
                    .await
                    .expect("handshake");
                count.fetch_add(1, Ordering::SeqCst);
                while let Some(Ok(message)) = shell.next().await {
                    if message.is_binary() && shell.send(message).await.is_err() {
                        break;
                    }
                }
                count.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (address, connected)
}

/// A server whose caller presents a stored API key that may only open
/// terminals.
struct Server {
    control_plane: ControlPlane,
    key: api_keys::Model,
    environment: environments::Model,
    shells: Arc<AtomicUsize>,
}

impl Server {
    /// `None` when no test database is available.
    async fn start() -> Option<Self> {
        let (worker, shells) = echoing_worker().await;
        let control_plane =
            ControlPlane::start(worker, LocalHostPolicy::unrestricted(), true).await?;
        let db = control_plane.state.db.as_ref();
        let now = chrono::Utc::now();
        let owner = users::ActiveModel {
            name: Set("Operator".to_string()),
            email: Set("operator@example.com".to_string()),
            email_verified: Set(true),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("owner");
        let admin = roles::ActiveModel {
            name: Set("admin".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("role");
        user_roles::ActiveModel {
            user_id: Set(owner.id),
            role_id: Set(admin.id),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("grant");
        let key = api_keys::ActiveModel {
            name: Set("terminal".to_string()),
            key_hash: Set("stored-hash".to_string()),
            key_prefix: Set("tk_test_".to_string()),
            user_id: Set(owner.id),
            role_type: Set(Role::Custom.to_string()),
            permissions: Set(Some(r#"["containers:exec"]"#.to_string())),
            is_active: Set(true),
            expires_at: Set(Some(now + chrono::Duration::hours(1))),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("key");
        let environment = environments::Entity::find_by_id(control_plane.environment_id)
            .one(db)
            .await
            .expect("read")
            .expect("environment");
        *control_plane.caller.lock().expect("caller") = AuthContext::new_api_key(
            owner,
            None,
            Some(vec![Permission::ContainersExec]),
            key.name.clone(),
            key.id,
        );
        Some(Self {
            control_plane,
            key,
            environment,
            shells,
        })
    }

    fn db(&self) -> &sea_orm::DatabaseConnection {
        self.control_plane.state.db.as_ref()
    }

    /// A terminal that works.
    async fn open(&self) -> Terminal {
        let (mut terminal, _) = tokio_tungstenite::connect_async(self.control_plane.terminal_url())
            .await
            .expect("the terminal opens");
        assert!(echoes(&mut terminal).await, "the shell answers");
        terminal
    }

    async fn write_key(&self, change: impl FnOnce(&mut api_keys::ActiveModel)) {
        let mut key: api_keys::ActiveModel = self.key.clone().into();
        // Also undoes what the last change was.
        key.is_active = Set(self.key.is_active);
        key.permissions = Set(self.key.permissions.clone());
        key.rotated_at = Set(None);
        change(&mut key);
        key.update(self.db()).await.expect("write the key");
    }

    async fn write_exec_enabled(&self, enabled: bool) {
        let mut environment: environments::ActiveModel = self.environment.clone().into();
        let mut config = self
            .environment
            .deployment_config
            .clone()
            .unwrap_or_default();
        config.container_exec_enabled = enabled;
        environment.deployment_config = Set(Some(config));
        environment
            .update(self.db())
            .await
            .expect("write the setting");
    }

    async fn rename_table(&self, from: &str, to: &str) {
        self.db()
            .execute_unprepared(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .await
            .expect("rename");
    }

    /// The terminal is closed with `expected` in its reason, and the worker's
    /// side of it too, which is what ends the shell there.
    async fn assert_closed(&self, mut terminal: Terminal, expected: &str) {
        let mut last = None;
        tokio::time::timeout(Duration::from_secs(15), async {
            // A client that goes on typing keeps nothing open.
            while terminal
                .send(Message::Binary(b"whoami\n".to_vec().into()))
                .await
                .is_ok()
            {
                match terminal.next().await {
                    Some(Ok(Message::Text(text))) => last = Some(text.to_string()),
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            while let Some(Ok(message)) = terminal.next().await {
                if let Message::Text(text) = message {
                    last = Some(text.to_string());
                }
            }
            while self.shells.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("still open: {expected}"));
        let event: serde_json::Value =
            serde_json::from_str(&last.unwrap_or_default()).expect("an event says why");
        assert_eq!(event["type"], "error", "{event}");
        let message = event["message"].as_str().unwrap_or_default();
        assert!(message.contains(expected), "{expected}: {message}");
    }
}

/// Whether the shell answers.
async fn echoes(terminal: &mut Terminal) -> bool {
    if terminal
        .send(Message::Binary(b"ping".to_vec().into()))
        .await
        .is_err()
    {
        return false;
    }
    let answer = tokio::time::timeout(Duration::from_secs(10), terminal.next()).await;
    matches!(answer, Ok(Some(Ok(Message::Binary(bytes)))) if bytes.as_ref() == b"ping")
}

#[tokio::test]
async fn an_open_terminal_ends_when_its_caller_loses_access() {
    let Some(server) = Server::start().await else {
        return;
    };

    let terminal = server.open().await;
    server.write_exec_enabled(false).await;
    server.assert_closed(terminal, "must be enabled").await;
    server.write_exec_enabled(true).await;

    let terminal = server.open().await;
    server.control_plane.member.store(false, Ordering::SeqCst);
    server.assert_closed(terminal, "team membership").await;
    server.control_plane.member.store(true, Ordering::SeqCst);

    // Still in the project, with a role that no longer includes it.
    server.control_plane.set_role(Some(Ok(TeamRole::Admin)));
    let terminal = server.open().await;
    server.control_plane.set_role(Some(Ok(TeamRole::Deployer)));
    server.assert_closed(terminal, "role on this project").await;
    server.control_plane.set_role(None);

    // The same when another server changed it, which this one still remembers
    // the old answer for.
    let remember = |role| *server.control_plane.remembered.lock().expect("remembered") = role;
    remember(Some(TeamRole::Admin));
    server.control_plane.set_role(Some(Ok(TeamRole::Admin)));
    let terminal = server.open().await;
    server.control_plane.set_role(Some(Ok(TeamRole::Deployer)));
    server.assert_closed(terminal, "role on this project").await;
    server.control_plane.set_role(Some(Ok(TeamRole::Admin)));
    let terminal = server.open().await;
    server.control_plane.member.store(false, Ordering::SeqCst);
    server.assert_closed(terminal, "team membership").await;
    server.control_plane.member.store(true, Ordering::SeqCst);
    remember(None);
    server.control_plane.set_role(None);

    let terminal = server.open().await;
    server.write_key(|key| key.is_active = Set(false)).await;
    server.assert_closed(terminal, "deactivated").await;
    server.write_key(|_| {}).await;

    let terminal = server.open().await;
    server
        .write_key(|key| key.permissions = Set(Some(r#"["projects:read"]"#.to_string())))
        .await;
    server.assert_closed(terminal, "containers:exec").await;
    server.write_key(|_| {}).await;

    let terminal = server.open().await;
    server
        .write_key(|key| key.rotated_at = Set(Some(chrono::Utc::now())))
        .await;
    server.assert_closed(terminal, "rotated").await;
    server.write_key(|_| {}).await;

    let terminal = server.open().await;
    api_keys::Entity::delete_by_id(server.key.id)
        .exec(server.db())
        .await
        .expect("delete the key");
    server.assert_closed(terminal, "deleted").await;
}

/// A database that is away for a moment ends nobody's terminal. One that stays
/// away does: a shell must not outlast its authorization by an outage.
#[tokio::test]
async fn an_open_terminal_survives_only_a_short_failure_to_check() {
    let Some(server) = Server::start().await else {
        return;
    };
    let mut terminal = server.open().await;

    // Several checks fail, then several pass.
    server.rename_table("api_keys", "api_keys_away").await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    server.rename_table("api_keys_away", "api_keys").await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(echoes(&mut terminal).await, "access never ended");

    // A project role that cannot be read is not a role without the permission.
    server.control_plane.set_role(Some(Err(())));
    tokio::time::sleep(Duration::from_millis(900)).await;
    server.control_plane.set_role(None);
    assert!(echoes(&mut terminal).await, "access never ended");

    server.rename_table("api_keys", "api_keys_away").await;
    server.assert_closed(terminal, "could not confirm").await;

    // The same for a check further on, which must not read as "not found".
    server.rename_table("api_keys_away", "api_keys").await;
    let mut terminal = server.open().await;
    server
        .rename_table("deployment_containers", "deployment_containers_away")
        .await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(echoes(&mut terminal).await, "access never ended");
}
