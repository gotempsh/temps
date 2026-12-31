// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Arc;
use std::time::Duration as StdDuration;

use super::*;
use crate::agent::types::{AgentKeyQuery, IssueAgentKeyRequest, PatchAgentProxySettings};
use crate::agent::{test_config, AgentGateway};
use crate::broker::UnavailableTokenlessBroker;
use crate::service::ServiceAccessService;
use crate::types::{AccessMethod, AccessPageQuery, SaveAccessService};
use crate::vault_types::*;
use base64::engine::general_purpose::STANDARD;
use sea_orm::PaginatorTrait;
use temps_core::{secret_string::SecretString, EncryptionService, NoopAuditLogger};
use temps_service_access_runtime::AuditSlot;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn requested_variables_are_validated_and_reserved_ones_refused() {
    let names = |list: &[&str]| list.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let valid = requested_env(&names(&["MY_TOKEN", "_X", "MY_TOKEN"])).unwrap();
    assert_eq!(valid.into_iter().collect::<Vec<_>>(), ["MY_TOKEN", "_X"]);
    for bad in [
        "",
        "lower",
        "1ST",
        "A-B",
        "TEMPS_API_KEY",
        "HTTPS_PROXY",
        "SSL_CERT_FILE",
        "CURL_CA_BUNDLE",
        "NODE_USE_ENV_PROXY",
    ] {
        let error = requested_env(&names(&[bad])).unwrap_err();
        assert!(
            matches!(error, AgentAccessError::Validation { field: "env", .. }),
            "{bad}: {error}"
        );
    }
    let many: Vec<String> = (0..=MAX_ENV_NAMES).map(|i| format!("V{i}")).collect();
    assert!(requested_env(&many).is_err());
}

#[test]
fn placeholders_cover_requested_and_provider_variables_with_a_fixed_value() {
    let names = ["CUSTOM".to_owned()].into_iter().collect();
    let placeholders = placeholders(names, &[AccessServiceProvider::Anthropic]);
    let pairs: Vec<_> = placeholders
        .iter()
        .map(|p| (p.name.as_str(), p.value.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("ANTHROPIC_API_KEY", PLACEHOLDER_VALUE),
            ("CUSTOM", PLACEHOLDER_VALUE)
        ]
    );
}

#[test]
fn session_tokens_are_prefixed_and_random() {
    let (a, b) = (new_token(), new_token());
    assert!(a.starts_with(SESSION_TOKEN_PREFIX));
    assert_eq!(a.len(), SESSION_TOKEN_PREFIX.len() + 43);
    assert_ne!(a, b);
}

const ADMIN: i32 = 9901;

/// The current secret of `key_id`, as authentication would present it.
async fn credential(
    db: &sea_orm::DatabaseConnection,
    key_id: i32,
) -> temps_authz::AgentKeyCredential {
    let key = temps_entities::api_keys::Entity::find_by_id(key_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    temps_authz::AgentKeyCredential::new(key.key_hash)
}

struct Fixture {
    _test: temps_test_utils::TestDatabase,
    db: Arc<sea_orm::DatabaseConnection>,
    access: ServiceAccessService,
    agent: Arc<AgentAccessService>,
    vault_id: String,
    bundle: AccessBundleResponse,
    other_bundle: AccessBundleResponse,
    service_ids: Vec<String>,
    key_id: i32,
}

async fn fixture(name: &str) -> Option<Fixture> {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping {name}: Docker unavailable");
        return None;
    }
    let test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let db = test.connection_arc();
    db.execute_unprepared(&format!(
        "INSERT INTO users (id,name,email,created_at,updated_at) VALUES ({ADMIN},'Admin','agent-admin@example.com',now(),now()); \
         INSERT INTO roles (name,created_at,updated_at) SELECT 'admin',now(),now() WHERE NOT EXISTS (SELECT 1 FROM roles WHERE name='admin'); \
         INSERT INTO user_roles (user_id,role_id,created_at,updated_at) SELECT {ADMIN},id,now(),now() FROM roles WHERE name='admin'; \
         INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9901,'Agents','repo','owner','/','main','nodejs','agent-tests',now(),now())"
    ))
    .await
    .unwrap();
    let encryption = Arc::new(EncryptionService::new(&"ab".repeat(32)).unwrap());
    let access = ServiceAccessService::new(
        db.clone(),
        encryption.clone(),
        Arc::new(UnavailableTokenlessBroker),
    );
    let vault = access
        .save_vault(
            9901,
            None,
            SaveAccessVault {
                name: "Agents".into(),
                service_ids: vec![],
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let mut service_ids = Vec::new();
    for (index, provider) in [Some(AccessServiceProvider::Anthropic), None]
        .into_iter()
        .enumerate()
    {
        let saved = access
            .save_service(
                9901,
                None,
                SaveAccessService {
                    vault_id: Some(vault.id.clone()),
                    name: format!("API {index}"),
                    policy: SandboxAccessPolicy {
                        provider,
                        origin: format!("https://api{index}.example.com"),
                        path_prefixes: vec!["/v1".into()],
                        methods: vec![AccessMethod::Get],
                        github_repository: None,
                        delivery: None,
                        log_path: false,
                    },
                    max_ttl_seconds: 900,
                    enabled: true,
                    credential: Some(SecretString::new("fixture-token")),
                    clear_credential: false,
                    expected_version: None,
                },
            )
            .await
            .unwrap();
        service_ids.push(saved.id);
    }
    let bundle = |name: &str, ids: Vec<String>| SaveAccessBundle {
        name: name.into(),
        service_ids: ids,
        ttl_seconds: 600,
        expected_version: None,
    };
    let first = access
        .save_bundle(9901, &vault.id, None, bundle("Coding", service_ids.clone()))
        .await
        .unwrap();
    let other = access
        .save_bundle(
            9901,
            &vault.id,
            None,
            bundle("Other", vec![service_ids[1].clone()]),
        )
        .await
        .unwrap();
    let gateway = Arc::new(
        AgentGateway::new(
            db.clone(),
            encryption,
            Arc::new(NoopAuditLogger),
            Arc::new(AuditSlot::default()),
        )
        .unwrap(),
    );
    let agent = Arc::new(AgentAccessService::new(
        db.clone(),
        test_config(db.clone()),
        gateway,
    ));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    agent
        .update_proxy_settings(
            PatchAgentProxySettings {
                enabled: Some(true),
                port: Some(port),
                public_host: Some("127.0.0.1".into()),
                bind_address: Some("127.0.0.1".into()),
            },
            |_| async {},
        )
        .await
        .unwrap();
    let (key, _secret) = agent
        .issue_key(
            &vault.id,
            ADMIN,
            IssueAgentKeyRequest {
                name: "Laptop agent".into(),
                bundle_id: first.id.clone(),
                expires_at: Utc::now() + Duration::days(30),
            },
            None,
        )
        .await
        .unwrap();
    Some(Fixture {
        _test: test,
        db,
        access,
        agent,
        vault_id: vault.id,
        bundle: first,
        other_bundle: other,
        service_ids,
        key_id: key.id,
    })
}

fn no_env() -> StartAgentSessionRequest {
    StartAgentSessionRequest { env: vec![] }
}

/// Sends a CONNECT through the agent listener with `token`, trusting only
/// the certificate the session response pinned, and returns the reply head.
async fn connect_through(session: &AgentSessionResponse, token: &str, host: &str) -> String {
    open_tunnel(session, token, host).await.0
}

/// [`connect_through`], keeping the connection open for the caller.
async fn open_tunnel(
    session: &AgentSessionResponse,
    token: &str,
    host: &str,
) -> (
    String,
    tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
) {
    let body: String = session
        .proxy
        .certificate_pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(
            base64::Engine::decode(&STANDARD, body).unwrap(),
        ))
        .unwrap();
    let config =
        rustls::ClientConfig::builder_with_provider(temps_core::tls_provider::crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect((session.proxy.host.as_str(), session.proxy.port))
        .await
        .unwrap();
    let name = rustls::pki_types::ServerName::try_from(session.proxy.server_name.clone()).unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .unwrap();
    tls.write_all(
        format!(
            "CONNECT {host} HTTP/1.1\r\nHost: {host}\r\nProxy-Authorization: Bearer {token}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let head = tokio::time::timeout(StdDuration::from_secs(10), async {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
            match tls.read(&mut byte).await {
                Ok(1) => head.push(byte[0]),
                _ => break,
            }
        }
        String::from_utf8_lossy(&head).into_owned()
    })
    .await
    .expect("the proxy answers a CONNECT within ten seconds");
    (head, tls)
}

fn refused(reply: &str) -> bool {
    reply.starts_with("HTTP/1.1 407")
}

#[tokio::test]
async fn an_agent_session_pins_its_bundle_and_is_served_until_it_ends() {
    let Some(f) = fixture("agent session lifecycle").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            StartAgentSessionRequest {
                env: vec!["EXTRA_TOKEN".into()],
            },
        )
        .await
        .unwrap();
    assert!(session.token.starts_with(SESSION_TOKEN_PREFIX));
    assert_eq!(session.bundle_version, f.bundle.version);
    assert_eq!(session.services.len(), 2);
    assert_eq!(session.proxy.host, "127.0.0.1");
    assert!(session
        .ca_certificate_pem
        .starts_with("-----BEGIN CERTIFICATE-----"));
    let lifetime = session.expires_at - Utc::now();
    assert!(lifetime <= Duration::seconds(600) && lifetime > Duration::seconds(590));
    let names: Vec<_> = session
        .placeholders
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, ["ANTHROPIC_API_KEY", "EXTRA_TOKEN"]);

    // Stored: only the token's hash, the key's consumer, no sandbox.
    let row = sessions::Entity::find_by_id(&session.session_id)
        .one(f.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.agent_token_hash.as_deref(),
        Some(token_hash(&session.token).as_str())
    );
    assert_eq!(row.consumer_kind, "api_key");
    assert_eq!(
        row.access_consumer_id.as_deref(),
        Some(AgentAccessService::consumer_id(f.key_id).as_str())
    );
    assert_eq!(row.sandbox_id, None);
    assert_eq!(row.grant_ids.len(), 2);

    // The listener hands the connection to the session's binding: the data
    // plane answers the CONNECT (200 for a host of the bundle), not the
    // listener's 407.
    assert_eq!(f.agent.gateway().live_sessions(), 1);
    let served = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    let outside = connect_through(&session, &session.token, "elsewhere.example.com:443").await;
    assert!(
        outside.starts_with("HTTP/1.1 403"),
        "the session's policy, not the listener, refuses other hosts: {outside}"
    );
    let forged = connect_through(&session, "tvs_not-a-session", "api0.example.com:443").await;
    assert!(refused(&forged), "{forged}");

    // Changing the bundle does not change a running session's version.
    let edited = f
        .access
        .save_bundle(
            9901,
            &f.vault_id,
            Some(f.bundle.id.clone()),
            SaveAccessBundle {
                name: "Coding".into(),
                service_ids: vec![f.service_ids[1].clone()],
                ttl_seconds: 600,
                expected_version: Some(f.bundle.version),
            },
        )
        .await
        .unwrap();
    assert!(edited.version > f.bundle.version);
    let row = sessions::Entity::find_by_id(&session.session_id)
        .one(f.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.bundle_version, f.bundle.version);

    // Renewal starts a session at the current version; the old one keeps
    // serving what it has until it expires.
    let renewed = f
        .agent
        .renew_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap();
    assert_ne!(renewed.session_id, session.session_id);
    assert_ne!(renewed.token, session.token);
    assert_eq!(renewed.bundle_version, edited.version);
    assert_eq!(renewed.services.len(), 1);
    assert_eq!(f.agent.gateway().live_sessions(), 2);

    // Ending is idempotent and cuts the session at once.
    f.agent
        .end_session(f.key_id, &session.session_id)
        .await
        .unwrap();
    f.agent
        .end_session(f.key_id, &session.session_id)
        .await
        .unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 1);
    let ended = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&ended), "{ended}");
    let revoked_grants = grants::Entity::find()
        .filter(grants::Column::Id.is_in(row.grant_ids.clone()))
        .filter(grants::Column::RevokedAt.is_not_null())
        .count(f.db.as_ref())
        .await
        .unwrap();
    assert_eq!(revoked_grants, 2);
    // An ended session cannot be renewed.
    let error = f
        .agent
        .renew_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::SessionEnded { .. }),
        "{error}"
    );
    // Another key cannot end this key's session.
    let error = f
        .agent
        .end_session(f.key_id + 1000, &renewed.session_id)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::SessionNotFound { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn revoking_the_key_ends_its_sessions_and_refuses_renewal() {
    let Some(f) = fixture("agent key revocation").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    // The key works only for its own bundle.
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.other_bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::KeyInactive { .. }),
        "{error}"
    );

    // The key's vault link is not a project or sandbox link: the vault's
    // links list leaves it out, and it cannot be unlinked on its own, which
    // would leave an active key that can never start a session.
    let links = f
        .access
        .list_vault_links(
            &f.vault_id,
            AccessPageQuery {
                page: None,
                page_size: None,
            },
        )
        .await
        .unwrap();
    assert!(
        links
            .items
            .iter()
            .all(|l| l.project_id.is_some() || l.sandbox_id.is_some()),
        "{:?}",
        links.items
    );
    assert_eq!(links.total, links.items.len() as u64);
    let agent_link = temps_entities::access_vault_links::Entity::find()
        .filter(temps_entities::access_vault_links::Column::VaultId.eq(f.vault_id.clone()))
        .filter(temps_entities::access_vault_links::Column::AccessConsumerId.is_not_null())
        .one(f.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let unlink_error = f
        .access
        .unlink_vault(&f.vault_id, &agent_link.id)
        .await
        .unwrap_err();
    assert!(
        matches!(
            unlink_error,
            crate::error::AccessError::Validation {
                field: "link_id",
                ..
            }
        ),
        "{unlink_error}"
    );
    assert!(f
        .agent
        .renew_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            &session.session_id,
            no_env()
        )
        .await
        .is_ok());

    let revoked = f.agent.revoke_key(&f.vault_id, f.key_id).await.unwrap();
    assert!(!revoked.active);
    assert_eq!(revoked.live_sessions, 0);
    let row = sessions::Entity::find_by_id(&session.session_id)
        .one(f.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(
        row.revoked_at.is_some(),
        "the database ends the key's sessions"
    );
    assert_eq!(f.agent.gateway().live_sessions(), 0);
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
    for error in [
        f.agent
            .renew_session(
                f.key_id,
                &credential(&f.db, f.key_id).await,
                &f.bundle.id,
                &session.session_id,
                no_env(),
            )
            .await
            .unwrap_err(),
        f.agent
            .start_session(
                f.key_id,
                &credential(&f.db, f.key_id).await,
                &f.bundle.id,
                no_env(),
            )
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, AgentAccessError::KeyInactive { .. }),
            "{error}"
        );
    }
    // Revoking again changes nothing.
    assert!(
        !f.agent
            .revoke_key(&f.vault_id, f.key_id)
            .await
            .unwrap()
            .active
    );
}

#[tokio::test]
async fn sessions_per_key_are_capped_and_a_demoted_issuer_cuts_them() {
    let Some(f) = fixture("agent session caps").await else {
        return;
    };
    let mut started = Vec::new();
    for _ in 0..MAX_SESSIONS_PER_KEY {
        started.push(
            f.agent
                .start_session(
                    f.key_id,
                    &credential(&f.db, f.key_id).await,
                    &f.bundle.id,
                    no_env(),
                )
                .await
                .unwrap(),
        );
    }
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::TooManyKeySessions { live, .. } if live == MAX_SESSIONS_PER_KEY),
        "{error}"
    );
    assert_eq!(f.agent.gateway().live_sessions(), started.len());

    // Agents sharing a full key each renew while their old session still
    // runs, twice over: a session that was renewed no longer counts.
    let mut generation: Vec<String> = started.iter().map(|s| s.session_id.clone()).collect();
    for _ in 0..2 {
        let mut next = Vec::new();
        for session_id in &generation {
            let renewed = f
                .agent
                .renew_session(
                    f.key_id,
                    &credential(&f.db, f.key_id).await,
                    &f.bundle.id,
                    session_id,
                    no_env(),
                )
                .await
                .unwrap();
            next.push(renewed.session_id);
        }
        generation = next;
    }
    // The first generation ended when the second was renewed: the key
    // holds its cap's worth of sessions and their replacements, no more.
    assert_eq!(
        live_agent_sessions(f.db.as_ref()).await,
        2 * MAX_SESSIONS_PER_KEY
    );
    // The cap still holds for a new session.
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::TooManyKeySessions { live, .. } if live == MAX_SESSIONS_PER_KEY),
        "{error}"
    );

    // The key acts with its issuer's authority: once they are no longer an
    // administrator, the proxy stops serving it on the next reconciliation.
    f.db.execute_unprepared(&format!("DELETE FROM user_roles WHERE user_id = {ADMIN}"))
        .await
        .unwrap();
    f.agent.gateway().reconcile().await.unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 0);
    let reply = connect_through(&started[0], &started[0].token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
}

async fn live_agent_sessions(db: &sea_orm::DatabaseConnection) -> i64 {
    sessions::Entity::find()
        .filter(sessions::Column::ConsumerKind.eq("api_key"))
        .filter(sessions::Column::RevokedAt.is_null())
        .filter(sessions::Column::ExpiresAt.gt(Utc::now()))
        .count(db)
        .await
        .unwrap() as i64
}

/// Renewing over and over, however fast, never holds more than the
/// session being renewed and its replacement: each renewal ends the
/// session the renewed one had replaced, and the proxy stops serving it.
#[tokio::test]
async fn a_chain_of_renewals_holds_at_most_two_live_sessions() {
    let Some(f) = fixture("agent session renewal chain").await else {
        return;
    };
    let first = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let mut current = first.session_id.clone();
    for _ in 0..(MAX_SESSIONS_PER_KEY * 3) {
        current = f
            .agent
            .renew_session(
                f.key_id,
                &credential(&f.db, f.key_id).await,
                &f.bundle.id,
                &current,
                no_env(),
            )
            .await
            .unwrap()
            .session_id;
        assert!(live_agent_sessions(f.db.as_ref()).await <= 2);
    }
    assert_eq!(live_agent_sessions(f.db.as_ref()).await, 2);
    assert_eq!(f.agent.gateway().live_sessions(), 2);
    // The first session, and its grants, ended along the way.
    let ended = sessions::Entity::find_by_id(&first.session_id)
        .one(f.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(ended.revoked_at.is_some());
    let live_grants = grants::Entity::find()
        .filter(grants::Column::Id.is_in(ended.grant_ids.clone()))
        .filter(grants::Column::RevokedAt.is_null())
        .count(f.db.as_ref())
        .await
        .unwrap();
    assert_eq!(live_grants, 0);
    let reply = connect_through(&first, &first.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
}

/// The instance cap counts every live session, renewed or not, so the
/// proxy can serve each one it issued: at the cap, a renewal is refused too.
#[tokio::test]
async fn the_instance_cap_counts_every_live_session_renewals_included() {
    let Some(f) = fixture("agent instance cap").await else {
        return;
    };
    // Another key fills the proxy to one place short of the cap.
    let (other, _) = f
        .agent
        .issue_key(
            &f.vault_id,
            ADMIN,
            IssueAgentKeyRequest {
                name: "Second agent".into(),
                bundle_id: f.bundle.id.clone(),
                expires_at: Utc::now() + Duration::days(30),
            },
            None,
        )
        .await
        .unwrap();
    let seed = f
        .agent
        .start_session(
            other.id,
            &credential(&f.db, other.id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    f.db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "INSERT INTO access_sessions SELECT (jsonb_populate_record(NULL::access_sessions, \
           to_jsonb(s) || jsonb_build_object('id', 'session_fill_' || g, \
             'agent_token_hash', encode(sha256(('fill' || g)::bytea), 'hex'), 'consent', '{}'::jsonb))).* \
         FROM access_sessions s, generate_series(1, $1) g WHERE s.id = $2",
        [
            (MAX_LIVE_SESSIONS - 2).into(),
            seed.session_id.clone().into(),
        ],
    ))
    .await
    .unwrap();
    assert_eq!(
        live_agent_sessions(f.db.as_ref()).await,
        MAX_LIVE_SESSIONS - 1
    );

    let last = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let full = |error: AgentAccessError| {
        assert!(
            matches!(error, AgentAccessError::ProxyFull { live } if live == MAX_LIVE_SESSIONS),
            "{error}"
        );
    };
    full(
        f.agent
            .start_session(
                f.key_id,
                &credential(&f.db, f.key_id).await,
                &f.bundle.id,
                no_env(),
            )
            .await
            .unwrap_err(),
    );
    // Its replacement would be one more session for the proxy to serve.
    full(
        f.agent
            .renew_session(
                f.key_id,
                &credential(&f.db, f.key_id).await,
                &f.bundle.id,
                &last.session_id,
                no_env(),
            )
            .await
            .unwrap_err(),
    );
}

/// An agent key's link has no project, and agents never use GitHub
/// repository services: it must not block saving a vault that holds one.
#[tokio::test]
async fn an_agent_key_does_not_block_a_vault_holding_a_github_service() {
    let Some(f) = fixture("agent key beside a GitHub service").await else {
        return;
    };
    let policy = SandboxAccessPolicy {
        provider: None,
        origin: "https://api.github.com".into(),
        path_prefixes: vec!["/repos/example/repository".into()],
        methods: vec![AccessMethod::Get],
        github_repository: Some(crate::types::GithubRepositoryAccess {
            connection_id: 1,
            owner: "example".into(),
            repository: "repository".into(),
            protocol: crate::types::GithubAccessProtocol::Api,
        }),
        delivery: None,
        log_path: false,
    };
    f.db.execute(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "INSERT INTO sandbox_access_services(id,project_id,name,policy,max_ttl_seconds,enabled) \
         VALUES('svc_git_agent',9901,'Repository',$1,60,true)",
        [serde_json::to_value(policy).unwrap().into()],
    ))
    .await
    .unwrap();
    let current = f.access.get_vault(9901, &f.vault_id).await.unwrap();
    let mut service_ids = f.service_ids.clone();
    service_ids.push("svc_git_agent".into());
    let saved = f
        .access
        .save_vault(
            9901,
            Some(f.vault_id.clone()),
            SaveAccessVault {
                name: "Agents and repository".into(),
                service_ids,
                expected_version: Some(current.vault.version),
            },
        )
        .await
        .unwrap();
    assert!(saved.service_ids.iter().any(|id| id == "svc_git_agent"));
}

#[tokio::test]
async fn turning_the_proxy_off_stops_serving_live_sessions() {
    let Some(f) = fixture("agent proxy turned off").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 1);
    let switch = |enabled| PatchAgentProxySettings {
        enabled: Some(enabled),
        port: None,
        public_host: None,
        bind_address: None,
    };
    f.agent
        .update_proxy_settings(switch(false), |_| async {})
        .await
        .unwrap();
    // Its binding is revoked at once, and the reconciler does not bring it
    // back while the proxy stays off.
    assert_eq!(f.agent.gateway().live_sessions(), 0);
    assert!(f
        .agent
        .gateway()
        .route(&token_hash(&session.token))
        .is_none());
    f.agent.gateway().reconcile().await.unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 0);

    // The session itself still runs: turning the proxy on serves it again.
    f.agent
        .update_proxy_settings(switch(true), |_| async {})
        .await
        .unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 1);
}

/// A save applies the stored settings, in commit order: one that committed
/// first but reaches the listener after a newer save cannot undo it.
#[tokio::test]
async fn an_older_proxy_save_applied_late_does_not_undo_a_newer_one() {
    let Some(f) = fixture("agent proxy apply order").await else {
        return;
    };
    assert!(f.agent.gateway().supervisor().accepting());
    // Hold the apply, as a request still applying would.
    let held = f.agent.proxy_apply.lock().await;
    let agent = Arc::clone(&f.agent);
    let older = tokio::spawn(async move {
        agent
            .update_proxy_settings(
                PatchAgentProxySettings {
                    enabled: Some(false),
                    port: None,
                    public_host: None,
                    bind_address: None,
                },
                |_| async {},
            )
            .await
    });
    // The older save commits "off" and waits to apply it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while f
        .agent
        .config
        .get_settings_uncached()
        .await
        .unwrap()
        .vault_agent_proxy
        .enabled
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the older save never committed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // A newer save commits "on" before the older one applies.
    f.agent
        .config
        .update_vault_agent_proxy_settings(|proxy| proxy.enabled = true)
        .await
        .unwrap();
    drop(held);

    let (status, _) = older.await.unwrap().unwrap();
    assert!(status.enabled, "{status:?}");
    assert!(f.agent.gateway().supervisor().accepting());
    assert!(matches!(
        f.agent.gateway().supervisor().state(),
        crate::agent::gateway::listener::ListenerState::Listening { .. }
    ));
}

async fn stored_proxy_enabled(f: &Fixture) -> bool {
    f.agent
        .config
        .get_settings_uncached()
        .await
        .unwrap()
        .vault_agent_proxy
        .enabled
}

/// Turning the proxy off takes effect even when the request is dropped
/// once the setting is saved, before the listener applied it.
#[tokio::test]
async fn a_disable_saved_by_a_dropped_request_still_cuts_access() {
    let Some(f) = fixture("agent proxy disable from a dropped request").await else {
        return;
    };
    f.agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 1);
    // Hold the apply, so the request is still applying when it is dropped.
    let held = f.agent.proxy_apply.lock().await;
    let mut request = Box::pin(f.agent.update_proxy_settings(
        PatchAgentProxySettings {
            enabled: Some(false),
            port: None,
            public_host: None,
            bind_address: None,
        },
        |_| async {},
    ));
    let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
    while stored_proxy_enabled(&f).await {
        assert!(
            std::time::Instant::now() < deadline,
            "the disable never saved"
        );
        assert!(
            tokio::time::timeout(StdDuration::from_millis(20), &mut request)
                .await
                .is_err(),
            "the request finished while the apply was held"
        );
    }
    // The client goes away right after the save.
    drop(request);
    drop(held);

    let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
    while f.agent.gateway().supervisor().accepting() || f.agent.gateway().live_sessions() > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "a saved disable left the proxy accepting agents"
        );
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    assert_eq!(f.agent.gateway().supervisor().listening_port(), None);
}

/// A saved setting whose apply did not happen, such as one whose read of
/// the stored settings failed, is applied from storage by the resync.
#[tokio::test]
async fn the_resync_applies_a_saved_setting_not_yet_in_force() {
    let Some(f) = fixture("agent proxy resync").await else {
        return;
    };
    f.agent
        .config
        .update_vault_agent_proxy_settings(|proxy| proxy.enabled = false)
        .await
        .unwrap();
    // Nothing is pending, so the resync leaves the listener alone.
    f.agent.resync_proxy_settings().await;
    assert!(f.agent.gateway().supervisor().accepting());
    // A save counted but not applied is read from storage and applied.
    f.agent
        .proxy_saved
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    f.agent.resync_proxy_settings().await;
    assert!(!f.agent.gateway().supervisor().accepting());
    assert_eq!(f.agent.gateway().supervisor().listening_port(), None);
    assert_eq!(
        f.agent
            .proxy_applied
            .load(std::sync::atomic::Ordering::SeqCst),
        f.agent
            .proxy_saved
            .load(std::sync::atomic::Ordering::SeqCst)
    );
}

/// A session the proxy did not serve is not returned as started: the
/// command would run with a token every connection refuses. It is ended
/// instead, so it holds no grants or capacity, and the caller can retry.
#[tokio::test]
async fn a_session_the_proxy_does_not_serve_is_ended_not_returned() {
    let Some(f) = fixture("agent session not served").await else {
        return;
    };
    let gateway = f.agent.gateway();
    gateway.set_apply_deadline(StdDuration::from_millis(300));
    gateway.stall_reconciliation(true);
    let presented = credential(&f.db, f.key_id).await;
    let error = f
        .agent
        .start_session(f.key_id, &presented, &f.bundle.id, no_env())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::SessionNotServed { .. }),
        "{error}"
    );
    assert_eq!(gateway.live_sessions(), 0);
    let live = sessions::Entity::find()
        .filter(sessions::Column::ConsumerKind.eq("api_key"))
        .filter(sessions::Column::RevokedAt.is_null())
        .count(f.db.as_ref())
        .await
        .unwrap();
    assert_eq!(live, 0, "the unserved session was ended");

    // Once the proxy applies again, a start is served.
    gateway.stall_reconciliation(false);
    gateway.set_apply_deadline(StdDuration::from_secs(10));
    f.agent
        .start_session(f.key_id, &presented, &f.bundle.id, no_env())
        .await
        .unwrap();
    assert_eq!(gateway.live_sessions(), 1);
}

/// An end that could not confirm the proxy cut the session says so, rather
/// than answering as if its connections were closed; ending it again,
/// once the proxy is free, cuts it.
#[tokio::test]
async fn an_end_the_proxy_could_not_confirm_is_reported_and_can_be_repeated() {
    let Some(f) = fixture("agent session end not confirmed").await else {
        return;
    };
    let gateway = f.agent.gateway();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(gateway.live_sessions(), 1);

    // A reconciliation under way holds the proxy past the end's deadline.
    gateway.set_apply_deadline(StdDuration::from_millis(300));
    gateway.stall_reconciliation(true);
    let busy = tokio::spawn({
        let gateway = Arc::clone(gateway);
        async move { gateway.reconcile().await }
    });
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let error = f
        .agent
        .end_session(f.key_id, &session.session_id)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AgentAccessError::SessionNotCut { session_id, .. } if *session_id == session.session_id),
        "{error}"
    );
    // The end itself is committed.
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!(row.revoked_at.is_some());

    busy.abort();
    let _ = busy.await;
    gateway.stall_reconciliation(false);
    f.agent
        .end_session(f.key_id, &session.session_id)
        .await
        .unwrap();
    assert!(gateway.route(&token_hash(&session.token)).is_none());
    assert_eq!(gateway.live_sessions(), 0);
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
}

/// While the access data model's copy runs, a bundle or service from
/// before the upgrade may have no revision yet. Its agent key still starts
/// sessions, from the bundle's services and the services' live policies.
#[tokio::test]
async fn a_bundle_the_copy_has_not_reached_still_starts_sessions() {
    let Some(f) = fixture("agent session before the copy").await else {
        return;
    };
    f.db.execute_unprepared(&format!(
        "INSERT INTO access_foundation_backfill(phase) VALUES ('bundles') ON CONFLICT DO NOTHING;
         DELETE FROM access_bundle_revision_services WHERE bundle_id = '{bundle}';
         DELETE FROM access_bundle_revisions WHERE bundle_id = '{bundle}';
         DELETE FROM access_service_revisions WHERE service_id = ANY(ARRAY[{services}]);",
        bundle = f.bundle.id,
        services = f
            .service_ids
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(","),
    ))
    .await
    .unwrap();

    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(session.services.len(), f.service_ids.len());
    assert_eq!(f.agent.gateway().live_sessions(), 1);
}

#[tokio::test]
async fn no_session_starts_while_the_agent_proxy_is_off() {
    let Some(f) = fixture("agent proxy off").await else {
        return;
    };
    f.agent
        .update_proxy_settings(
            PatchAgentProxySettings {
                enabled: Some(false),
                port: None,
                public_host: None,
                bind_address: None,
            },
            |_| async {},
        )
        .await
        .unwrap();
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AgentAccessError::ProxyDisabled), "{error}");
    let written = sessions::Entity::find()
        .filter(sessions::Column::ConsumerKind.eq("api_key"))
        .count(f.db.as_ref())
        .await
        .unwrap();
    assert_eq!(
        written, 0,
        "nothing is written before the proxy can serve it"
    );
}

#[tokio::test]
async fn a_session_never_outlives_its_key() {
    let Some(f) = fixture("session capped at key expiry").await else {
        return;
    };
    // The bundle allows ten minutes; the key expires in five.
    let key_expiry = Utc::now() + Duration::seconds(300);
    f.db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE api_keys SET expires_at = $1 WHERE id = $2",
        [key_expiry.into(), f.key_id.into()],
    ))
    .await
    .unwrap();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert!(
        (session.expires_at - key_expiry).num_milliseconds().abs() < 1_000,
        "session ends at {}, key at {key_expiry}",
        session.expires_at
    );
    let renewed = f
        .agent
        .renew_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap();
    assert!(renewed.expires_at <= key_expiry + Duration::seconds(1));

    // A key about to expire cannot start a session that would last no time.
    f.db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE api_keys SET expires_at = $1 WHERE id = $2",
        [(Utc::now() + Duration::seconds(20)).into(), f.key_id.into()],
    ))
    .await
    .unwrap();
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            AgentAccessError::Validation {
                field: "expires_at",
                ..
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn listing_keys_past_the_last_page_is_empty_not_a_failure() {
    let Some(f) = fixture("agent key list paging").await else {
        return;
    };
    let first = f
        .agent
        .list_keys(&f.vault_id, AgentKeyQuery::default())
        .await
        .unwrap();
    assert_eq!(
        (first.total, first.items.len(), first.page_size),
        (1, 1, 20)
    );
    // A page number far past the end (or one whose offset would overflow)
    // is an empty page.
    let past = f
        .agent
        .list_keys(
            &f.vault_id,
            AgentKeyQuery {
                page: Some(u64::MAX),
                page_size: Some(0),
            },
        )
        .await
        .unwrap();
    assert!(past.items.is_empty());
    assert_eq!(past.page_size, 1);
}

/// Two keys of the same bundle: each renews and ends only its own
/// sessions, so one agent cannot cut, or take over, another's access.
#[tokio::test]
async fn a_key_cannot_renew_or_end_another_key_s_session_of_the_same_bundle() {
    let Some(f) = fixture("agent session ownership").await else {
        return;
    };
    let (other, _secret) = f
        .agent
        .issue_key(
            &f.vault_id,
            ADMIN,
            IssueAgentKeyRequest {
                name: "Second agent".into(),
                bundle_id: f.bundle.id.clone(),
                expires_at: Utc::now() + Duration::days(30),
            },
            None,
        )
        .await
        .unwrap();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();

    let renewed = f
        .agent
        .renew_session(
            other.id,
            &credential(&f.db, other.id).await,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap_err();
    let ended = f
        .agent
        .end_session(other.id, &session.session_id)
        .await
        .unwrap_err();
    for error in [renewed, ended] {
        assert!(
            matches!(
                &error,
                AgentAccessError::SessionNotFound { session_id, api_key_id }
                    if session_id == &session.session_id && *api_key_id == other.id
            ),
            "{error}"
        );
    }
    let row = sessions::Entity::find_by_id(&session.session_id)
        .one(f.db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(row.revoked_at.is_none(), "the owner's session is untouched");
    assert_eq!(live_agent_sessions(f.db.as_ref()).await, 1);

    // The owner still renews and ends it.
    let renewal = f
        .agent
        .renew_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap();
    f.agent
        .end_session(f.key_id, &renewal.session_id)
        .await
        .unwrap();
}

async fn session_row(db: &sea_orm::DatabaseConnection, id: &str) -> Option<sessions::Model> {
    sessions::Entity::find_by_id(id).one(db).await.unwrap()
}

async fn session_grants(
    db: &sea_orm::DatabaseConnection,
    session: &sessions::Model,
) -> Vec<temps_entities::access_grants::Model> {
    temps_entities::access_grants::Entity::find()
        .filter(temps_entities::access_grants::Column::Id.is_in(session.grant_ids.clone()))
        .all(db)
        .await
        .unwrap()
}

/// A request that authenticated with the key's secret before a rotation
/// committed cannot open a session after it: the rotation's cut ended the
/// sessions present, and this one would have come after it.
#[tokio::test]
async fn a_request_authenticated_before_a_rotation_cannot_start_a_session_after_it() {
    let Some(f) = fixture("agent key rotation race").await else {
        return;
    };
    let before = credential(&f.db, f.key_id).await;
    let keys = temps_auth::ApiKeyService::new(f.db.clone());
    keys.rotate_api_key(ADMIN, f.key_id).await.unwrap();

    for renewing in [false, true] {
        let error = if renewing {
            let live = f
                .agent
                .start_session(
                    f.key_id,
                    &credential(&f.db, f.key_id).await,
                    &f.bundle.id,
                    no_env(),
                )
                .await
                .unwrap();
            f.agent
                .renew_session(f.key_id, &before, &f.bundle.id, &live.session_id, no_env())
                .await
                .unwrap_err()
        } else {
            f.agent
                .start_session(f.key_id, &before, &f.bundle.id, no_env())
                .await
                .unwrap_err()
        };
        assert!(
            matches!(error, AgentAccessError::KeyRotated { api_key_id } if api_key_id == f.key_id),
            "{error}"
        );
    }
    // Only the session the new secret started exists.
    let live = sessions::Entity::find()
        .filter(sessions::Column::ConsumerKind.eq("api_key"))
        .filter(sessions::Column::RevokedAt.is_null())
        .count(f.db.as_ref())
        .await
        .unwrap();
    assert_eq!(live, 1);
}

#[tokio::test]
async fn rotating_an_agent_key_ends_its_sessions_and_keeps_its_bundle() {
    let Some(f) = fixture("agent key rotation").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 1);

    let keys = temps_auth::ApiKeyService::new(f.db.clone());
    let rotated = keys.rotate_api_key(ADMIN, f.key_id).await.unwrap();

    // The old secret's sessions and grants end with the rotation.
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!(row.revoked_at.is_some(), "rotation ends the key's sessions");
    assert!(session_grants(f.db.as_ref(), &row)
        .await
        .iter()
        .all(|g| g.revoked_at.is_some()));
    f.agent.gateway().apply_now().await.unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 0);
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
    let error = f
        .agent
        .renew_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::SessionEnded { .. }),
        "{error}"
    );

    // The replacement is the same agent key, scoped to the same bundle, and
    // starts a session of its own.
    assert!(rotated.api_key.starts_with(temps_auth::AGENT_KEY_PREFIX));
    let validated = keys
        .validate_api_key_with_scope(&rotated.api_key, None)
        .await
        .unwrap();
    assert_eq!(validated.id, f.key_id);
    assert_eq!(validated.bundle_id.as_deref(), Some(f.bundle.id.as_str()));
    assert_eq!(validated.role, Some(temps_auth::Role::VaultLauncher));
    let fresh = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let reply = connect_through(&fresh, &fresh.token, "api0.example.com:443").await;
    assert!(!refused(&reply), "{reply}");
}

#[tokio::test]
async fn ending_a_session_while_its_key_rotates_does_not_deadlock() {
    let Some(f) = fixture("agent session end during a rotation").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    // A third transaction holds the session row, so the end and the
    // rotation both reach it, the end first, before either can finish.
    let holder = f.db.begin().await.unwrap();
    holder
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT 1 FROM access_sessions WHERE id = $1 FOR UPDATE",
            [session.session_id.clone().into()],
        ))
        .await
        .unwrap();
    let end = tokio::spawn({
        let agent = Arc::clone(&f.agent);
        let (key_id, session_id) = (f.key_id, session.session_id.clone());
        async move { agent.end_session(key_id, &session_id).await }
    });
    tokio::time::sleep(StdDuration::from_millis(300)).await;
    let rotate = tokio::spawn({
        let keys = temps_auth::ApiKeyService::new(f.db.clone());
        let key_id = f.key_id;
        async move { keys.rotate_api_key(ADMIN, key_id).await.map(|_| ()) }
    });
    tokio::time::sleep(StdDuration::from_millis(300)).await;
    holder.commit().await.unwrap();

    let ended = tokio::time::timeout(StdDuration::from_secs(20), end)
        .await
        .unwrap()
        .unwrap();
    let rotated = tokio::time::timeout(StdDuration::from_secs(20), rotate)
        .await
        .unwrap()
        .unwrap();
    assert!(ended.is_ok(), "the end is not aborted: {ended:?}");
    assert!(rotated.is_ok(), "the rotation is not aborted: {rotated:?}");
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!(row.revoked_at.is_some());
    assert!(session_grants(f.db.as_ref(), &row)
        .await
        .iter()
        .all(|g| g.revoked_at.is_some()));
}

#[tokio::test]
async fn moving_an_agent_key_s_expiry_earlier_cuts_its_sessions() {
    let Some(f) = fixture("agent key expiry shortened").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let keys = temps_auth::ApiKeyService::new(f.db.clone());

    // Earlier than the session's end: the session and its grants end then.
    let expiry = Utc::now() + Duration::seconds(120);
    assert!(expiry < session.expires_at);
    keys.update_api_key(
        ADMIN,
        f.key_id,
        temps_auth::UpdateApiKeyRequest {
            allowed_cidrs: None,
            name: None,
            is_active: None,
            permissions: None,
            expires_at: Some(Some(expiry)),
        },
        temps_auth::KeyCaller::confirmed_session(true),
    )
    .await
    .unwrap();
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!(row.revoked_at.is_none());
    assert!(
        (row.expires_at - expiry).num_milliseconds().abs() < 1,
        "session ends at {}, key at {expiry}",
        row.expires_at
    );
    let grants = session_grants(f.db.as_ref(), &row).await;
    assert!(!grants.is_empty());
    assert!(grants.iter().all(|g| g.expires_at <= expiry), "{grants:?}");

    // Later again: nothing is extended.
    keys.update_api_key(
        ADMIN,
        f.key_id,
        temps_auth::UpdateApiKeyRequest {
            allowed_cidrs: None,
            name: None,
            is_active: None,
            permissions: None,
            expires_at: Some(Some(Utc::now() + Duration::days(20))),
        },
        temps_auth::KeyCaller::confirmed_session(true),
    )
    .await
    .unwrap();
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!((row.expires_at - expiry).num_milliseconds().abs() < 1);

    // An expiry already past (the endpoint refuses one; a direct write does
    // not) ends them, and the proxy stops serving the token.
    f.db.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "UPDATE api_keys SET expires_at = now() - interval '1 second' WHERE id = $1",
        [f.key_id.into()],
    ))
    .await
    .unwrap();
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!(row.revoked_at.is_some());
    assert!(session_grants(f.db.as_ref(), &row)
        .await
        .iter()
        .all(|g| g.revoked_at.is_some()));
    f.agent.gateway().apply_now().await.unwrap();
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
}

/// A session token is used where its key may be: the proxy refuses it from
/// outside the key's allowed networks, exactly as it refuses an unknown
/// token, and a changed list holds for the next connection.
#[tokio::test]
async fn a_session_is_served_only_from_its_key_s_allowed_networks() {
    let Some(f) = fixture("agent key allowed networks").await else {
        return;
    };
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let host = "api0.example.com:443";
    let reply = connect_through(&session, &session.token, host).await;
    assert!(!refused(&reply), "a key without a list: {reply}");

    let keys = temps_auth::ApiKeyService::new(f.db.clone());
    let allow = |cidr: &'static str| {
        let (keys, f) = (&keys, &f);
        async move {
            keys.update_api_key(
                ADMIN,
                f.key_id,
                temps_auth::UpdateApiKeyRequest {
                    name: None,
                    is_active: None,
                    permissions: None,
                    expires_at: None,
                    allowed_cidrs: Some(vec![cidr.to_owned()]),
                },
                temps_auth::KeyCaller::confirmed_session(true),
            )
            .await
            .unwrap();
        }
    };

    // What the API key routes run after a change, without a reconciliation.
    // The connections here come from loopback.
    allow("203.0.113.0/24").await;
    f.agent
        .gateway()
        .cut_ended_sessions_of_key(f.key_id)
        .await
        .unwrap();
    let reply = connect_through(&session, &session.token, host).await;
    assert!(refused(&reply), "{reply}");
    let unknown = connect_through(&session, &new_token(), host).await;
    assert_eq!(reply, unknown, "the refusal says nothing about the list");
    assert_eq!(
        f.agent.gateway().live_sessions(),
        1,
        "the session itself goes on for the allowed networks"
    );

    // The reconciliation reads the same list.
    f.agent.gateway().apply_now().await.unwrap();
    let reply = connect_through(&session, &session.token, host).await;
    assert!(refused(&reply), "{reply}");

    allow("127.0.0.0/8").await;
    f.agent.gateway().apply_now().await.unwrap();
    let reply = connect_through(&session, &session.token, host).await;
    assert!(!refused(&reply), "{reply}");
}

#[tokio::test]
async fn deleting_an_agent_key_from_the_api_keys_list_ends_its_sessions() {
    let Some(f) = fixture("agent key deleted from the key list").await else {
        return;
    };
    let before_delete = credential(&f.db, f.key_id).await;
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 1);

    temps_auth::ApiKeyService::new(f.db.clone())
        .delete_api_key(ADMIN, f.key_id)
        .await
        .unwrap();
    assert!(session_row(f.db.as_ref(), &session.session_id)
        .await
        .is_none());
    f.agent.gateway().apply_now().await.unwrap();
    assert_eq!(f.agent.gateway().live_sessions(), 0);
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
    let error = f
        .agent
        .renew_session(
            f.key_id,
            &before_delete,
            &f.bundle.id,
            &session.session_id,
            no_env(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentAccessError::KeyInactive { .. }),
        "{error}"
    );
}

/// A revocation whose cut the proxy could not confirm says so, rather than
/// answering as if the key's sessions were closed; revoking it again, once
/// the proxy is free, cuts them without waiting for a reconciliation.
#[tokio::test]
async fn a_revocation_the_proxy_could_not_cut_is_reported_and_can_be_repeated() {
    let Some(f) = fixture("agent key revocation not confirmed").await else {
        return;
    };
    let gateway = f.agent.gateway();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(gateway.live_sessions(), 1);

    // A reconciliation under way holds the proxy past the revocation's deadline.
    gateway.set_apply_deadline(StdDuration::from_millis(300));
    gateway.stall_reconciliation(true);
    let busy = tokio::spawn({
        let gateway = Arc::clone(gateway);
        async move { gateway.reconcile().await }
    });
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let error = f.agent.revoke_key(&f.vault_id, f.key_id).await.unwrap_err();
    assert!(
        matches!(&error, AgentAccessError::KeyNotCut { api_key_id, .. } if *api_key_id == f.key_id),
        "{error}"
    );
    // The revocation itself is committed.
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert!(row.revoked_at.is_some());

    busy.abort();
    let _ = busy.await;
    gateway.stall_reconciliation(false);
    // Repeating cuts it directly, even while reconciliations keep stalling.
    let revoked = f.agent.revoke_key(&f.vault_id, f.key_id).await.unwrap();
    assert!(!revoked.active);
    assert!(gateway.route(&token_hash(&session.token)).is_none());
    assert_eq!(gateway.live_sessions(), 0);
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
}

/// A revocation is confirmed only once the tunnels the key's sessions had
/// open are closed, not as soon as their bindings refuse new ones.
#[tokio::test]
async fn a_revocation_waits_for_the_key_s_open_tunnels_to_close() {
    let Some(f) = fixture("agent key revocation closes tunnels").await else {
        return;
    };
    let gateway = f.agent.gateway();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let binding = gateway.binding_of(&session.session_id).await.unwrap();
    let (reply, tunnel) = open_tunnel(&session, &session.token, "api0.example.com:443").await;
    assert!(!refused(&reply), "{reply}");
    assert!(binding.status().open_connections > 0);

    f.agent.revoke_key(&f.vault_id, f.key_id).await.unwrap();
    assert_eq!(
        binding.status().open_connections,
        0,
        "the revocation answered while the key's tunnel was still open"
    );
    drop(tunnel);
}

/// A reconciliation that stops serving a key's ended session before the
/// key cut runs keeps its binding until its tunnels close, so the cut still
/// waits on them instead of finding nothing and confirming at once.
#[tokio::test]
async fn a_key_cut_waits_on_tunnels_a_reconciliation_cut_first() {
    let Some(f) = fixture("agent key cut after a reconciliation").await else {
        return;
    };
    let gateway = f.agent.gateway();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    let binding = gateway.binding_of(&session.session_id).await.unwrap();
    let (reply, tunnel) = open_tunnel(&session, &session.token, "api0.example.com:443").await;
    assert!(!refused(&reply), "{reply}");

    // The session ends in storage, and a reconciliation sees it first.
    f.db.execute_unprepared(&format!(
        "UPDATE access_sessions SET revoked_at = now() WHERE id = '{}'",
        session.session_id
    ))
    .await
    .unwrap();
    gateway.reconcile().await.unwrap();
    assert_eq!(gateway.live_sessions(), 0);
    assert_eq!(gateway.closing_bindings(f.key_id), 1);

    gateway.cut_ended_sessions_of_key(f.key_id).await.unwrap();
    assert_eq!(binding.status().open_connections, 0);
    assert_eq!(gateway.closing_bindings(f.key_id), 0);
    drop(tunnel);
}

/// Deleting, deactivating or rotating an agent key from the API keys list
/// waits for the proxy to cut the key's ended sessions, without a
/// reconciliation, and reports when it could not; a key still live (its
/// expiry moved, not past) keeps its sessions served.
#[tokio::test]
async fn an_agent_key_change_waits_for_the_proxy_to_cut_its_ended_sessions() {
    use temps_auth::AgentKeyChangeListener;
    let Some(f) = fixture("agent key change cut").await else {
        return;
    };
    let gateway = f.agent.gateway();
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(gateway.live_sessions(), 1);

    // A change that ends nothing cuts nothing.
    gateway.agent_key_changed(f.key_id).await.unwrap();
    assert_eq!(gateway.live_sessions(), 1);

    // Ended in storage, but the proxy is busy past the deadline: reported.
    let keys = temps_auth::ApiKeyService::new(f.db.clone());
    keys.deactivate_api_key(ADMIN, f.key_id).await.unwrap();
    gateway.set_apply_deadline(StdDuration::from_millis(300));
    gateway.stall_reconciliation(true);
    let busy = tokio::spawn({
        let gateway = Arc::clone(gateway);
        async move { gateway.reconcile().await }
    });
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let error = gateway.agent_key_changed(f.key_id).await.unwrap_err();
    assert_eq!(error.api_key_id, f.key_id);
    assert!(gateway.route(&token_hash(&session.token)).is_some());
    busy.abort();
    let _ = busy.await;

    // Once the proxy is free it cuts at once; no reconciliation runs here.
    gateway.agent_key_changed(f.key_id).await.unwrap();
    assert!(gateway.route(&token_hash(&session.token)).is_none());
    assert_eq!(gateway.live_sessions(), 0);
    let reply = connect_through(&session, &session.token, "api0.example.com:443").await;
    assert!(refused(&reply), "{reply}");
    gateway.stall_reconciliation(false);
}

/// Makes the next `failures` attempts to end an agent session fail inside
/// their transaction, as a database error before the commit would. A
/// sequence counts them: it advances even in a transaction that rolls back.
async fn fail_session_ends(db: &sea_orm::DatabaseConnection, failures: i64) {
    db.execute_unprepared(&format!(
        "CREATE SEQUENCE test_end_failures; \
         CREATE FUNCTION test_fail_session_end() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF nextval('test_end_failures') <= {failures} THEN \
           RAISE EXCEPTION 'injected failure ending agent session'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER test_fail_session_end BEFORE UPDATE OF revoked_at ON access_sessions \
           FOR EACH ROW WHEN (OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL) \
           EXECUTE FUNCTION test_fail_session_end();"
    ))
    .await
    .unwrap();
}

async fn stop_failing_session_ends(db: &sea_orm::DatabaseConnection) {
    db.execute_unprepared(
        "DROP TRIGGER test_fail_session_end ON access_sessions; \
         DROP FUNCTION test_fail_session_end(); DROP SEQUENCE test_end_failures;",
    )
    .await
    .unwrap();
}

/// The proxy did not serve a new session, and the first tries at ending it
/// failed before they committed: it is retried and ended, not left live.
#[tokio::test]
async fn an_unserved_session_whose_end_fails_at_first_is_still_ended() {
    let Some(f) = fixture("unserved session end retried").await else {
        return;
    };
    let gateway = f.agent.gateway();
    gateway.set_apply_deadline(StdDuration::from_millis(300));
    gateway.stall_reconciliation(true);
    fail_session_ends(f.db.as_ref(), 2).await;
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    stop_failing_session_ends(f.db.as_ref()).await;
    gateway.stall_reconciliation(false);
    assert!(
        matches!(
            error,
            AgentAccessError::SessionNotServed {
                cleanup: crate::agent::error::UnservedCleanup::Ended,
                ..
            }
        ),
        "{error}"
    );
    assert!(error.to_string().contains("so it was ended"), "{error}");
    assert_eq!(live_agent_sessions(f.db.as_ref()).await, 0);
}

/// When ending an unserved session keeps failing, the answer says the end
/// is pending and when the session expires, rather than that it was ended.
#[tokio::test]
async fn an_unserved_session_that_cannot_be_ended_is_reported_pending() {
    let Some(f) = fixture("unserved session end pending").await else {
        return;
    };
    let gateway = f.agent.gateway();
    gateway.set_apply_deadline(StdDuration::from_millis(300));
    gateway.stall_reconciliation(true);
    fail_session_ends(f.db.as_ref(), 1_000).await;
    // A clock that reads nanoseconds, which PostgreSQL does not store.
    super::CLOCK_EXTRA_NANOS.with(|extra| extra.set(789));
    let error = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap_err();
    stop_failing_session_ends(f.db.as_ref()).await;
    gateway.stall_reconciliation(false);
    let AgentAccessError::SessionNotServed {
        session_id,
        cleanup: crate::agent::error::UnservedCleanup::Pending { expires_at },
        ..
    } = &error
    else {
        panic!("expected a pending cleanup: {error}");
    };
    let message = error.to_string();
    assert!(message.contains("still pending"), "{message}");
    assert!(!message.contains("so it was ended"), "{message}");
    let row = session_row(f.db.as_ref(), session_id).await.unwrap();
    assert!(row.revoked_at.is_none(), "the end did not commit");
    // The 503 reports the expiry the row holds.
    assert_eq!(row.expires_at, *expires_at);
    super::CLOCK_EXTRA_NANOS.with(|extra| extra.set(0));
    // It was never handed out; ending it later works.
    f.agent.end_session(f.key_id, session_id).await.unwrap();
}

/// A started session reports the expiry its row holds, even on a clock
/// that reads nanoseconds, which PostgreSQL does not store.
#[tokio::test]
async fn a_started_session_reports_the_expiry_its_row_holds() {
    let Some(f) = fixture("agent session expiry precision").await else {
        return;
    };
    super::CLOCK_EXTRA_NANOS.with(|extra| extra.set(789));
    let session = f
        .agent
        .start_session(
            f.key_id,
            &credential(&f.db, f.key_id).await,
            &f.bundle.id,
            no_env(),
        )
        .await
        .unwrap();
    super::CLOCK_EXTRA_NANOS.with(|extra| extra.set(0));
    let row = session_row(f.db.as_ref(), &session.session_id)
        .await
        .unwrap();
    assert_eq!(session.expires_at, row.expires_at);
}

/// The live sessions that replace `renewed`.
async fn live_replacements(db: &sea_orm::DatabaseConnection, renewed: &str) -> Vec<String> {
    #[derive(FromQueryResult)]
    struct Row {
        id: String,
    }
    Row::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT id FROM access_sessions WHERE consent->>'renews' = $1 \
         AND revoked_at IS NULL AND expires_at > now() ORDER BY id",
        [renewed.into()],
    ))
    .all(db)
    .await
    .unwrap()
    .into_iter()
    .map(|row| row.id)
    .collect()
}

/// A renewal retried because its first response was lost leaves one
/// replacement: the retry ends the one whose token never arrived, and two
/// renewals of one session at once leave one too.
#[tokio::test]
async fn a_retried_renewal_leaves_a_single_replacement() {
    let Some(f) = fixture("agent renewal retried").await else {
        return;
    };
    let presented = credential(&f.db, f.key_id).await;
    let first = f
        .agent
        .start_session(f.key_id, &presented, &f.bundle.id, no_env())
        .await
        .unwrap();
    let lost = f
        .agent
        .renew_session(
            f.key_id,
            &presented,
            &f.bundle.id,
            &first.session_id,
            no_env(),
        )
        .await
        .unwrap();
    let retried = f
        .agent
        .renew_session(
            f.key_id,
            &presented,
            &f.bundle.id,
            &first.session_id,
            no_env(),
        )
        .await
        .unwrap();
    assert_eq!(
        live_replacements(f.db.as_ref(), &first.session_id).await,
        vec![retried.session_id.clone()]
    );
    let superseded = session_row(f.db.as_ref(), &lost.session_id).await.unwrap();
    assert!(superseded.revoked_at.is_some());
    assert!(session_grants(f.db.as_ref(), &superseded)
        .await
        .iter()
        .all(|g| g.revoked_at.is_some()));
    // The renewed session keeps serving; the superseded one does not.
    assert!(!refused(
        &connect_through(&first, &first.token, "api0.example.com:443").await
    ));
    assert!(refused(
        &connect_through(&lost, &lost.token, "api0.example.com:443").await
    ));
    assert!(!refused(
        &connect_through(&retried, &retried.token, "api0.example.com:443").await
    ));

    // Two renewals of the same session racing each other.
    let race = |agent: Arc<AgentAccessService>| {
        let (key_id, bundle, renewed, presented) = (
            f.key_id,
            f.bundle.id.clone(),
            retried.session_id.clone(),
            presented.clone(),
        );
        tokio::spawn(async move {
            agent
                .renew_session(key_id, &presented, &bundle, &renewed, no_env())
                .await
                .map(|session| session.session_id)
        })
    };
    let (a, b) = (race(Arc::clone(&f.agent)), race(Arc::clone(&f.agent)));
    // The renewal that commits first can be superseded by the other before
    // its own check that the proxy serves it; it then reports the session
    // unserved, as documented, and the other one is the replacement.
    let mut served = Vec::new();
    for outcome in [a.await.unwrap(), b.await.unwrap()] {
        match outcome {
            Ok(session_id) => served.push(session_id),
            Err(error) => assert!(
                matches!(error, AgentAccessError::SessionNotServed { .. }),
                "{error}"
            ),
        }
    }
    let live = live_replacements(f.db.as_ref(), &retried.session_id).await;
    assert_eq!(live.len(), 1, "{live:?}");
    assert!(served.contains(&live[0]), "{live:?} {served:?}");
    assert!(live_agent_sessions(f.db.as_ref()).await <= 2);
}

/// The listener binds the address saved in its settings, and a bind
/// address that is not an IP address is refused before anything is saved.
#[tokio::test]
async fn the_agent_proxy_listens_on_its_configured_bind_address() {
    let Some(f) = fixture("agent proxy bind address").await else {
        return;
    };
    let supervisor = f.agent.gateway().supervisor();
    let address = supervisor.listening_address().unwrap();
    assert_eq!(address.ip(), std::net::IpAddr::from([127, 0, 0, 1]));
    let status = f.agent.proxy_status().await.unwrap();
    assert_eq!(status.bind_address, "127.0.0.1");

    for bad in ["localhost", "10.0.0.5:7443", "", "0.0.0.0/0"] {
        let error = f
            .agent
            .update_proxy_settings(
                PatchAgentProxySettings {
                    enabled: None,
                    port: None,
                    public_host: None,
                    bind_address: Some(bad.into()),
                },
                |_| async {},
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                AgentAccessError::ProxySetting {
                    field: "bind_address",
                    ..
                }
            ),
            "{bad}: {error}"
        );
    }
    let stored = f.agent.config.get_settings_uncached().await.unwrap();
    assert_eq!(
        stored.vault_agent_proxy.bind_address,
        std::net::IpAddr::from([127, 0, 0, 1])
    );
    assert_eq!(supervisor.listening_address(), Some(address));
}
