// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

/// A migrated database and a `DomainService` over it; `None` when no
/// container runtime is available.
async fn domains_test_service(
    test_name: &str,
) -> Option<(temps_test_utils::TestDatabase, DomainService)> {
    let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            eprintln!("Docker unavailable; skipping {test_name}: {error}");
            return None;
        }
        Err(error) => panic!("failed to create test database for {test_name}: {error}"),
    };
    let encryption = Arc::new(
        temps_core::EncryptionService::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("encryption service"),
    );
    let repository = Arc::new(temps_domains::tls::DefaultCertificateRepository::new(
        test_db.db.clone(),
        encryption.clone(),
    ));
    let provider = Arc::new(temps_domains::tls::providers::LetsEncryptProvider::new(
        repository.clone(),
    ));
    let service = DomainService::new(test_db.db.clone(), provider, repository, encryption);
    Some((test_db, service))
}

fn domain_row(name: &str) -> temps_entities::domains::ActiveModel {
    use sea_orm::ActiveValue::Set;
    temps_entities::domains::ActiveModel {
        domain: Set(name.to_string()),
        status: Set("pending".to_string()),
        is_wildcard: Set(false),
        verification_method: Set("http-01".to_string()),
        ..Default::default()
    }
}

/// A legacy row of `name` the canonical-row migration set aside: a
/// spelling that differs from the live row's only in case.
fn superseded_row(name: &str) -> temps_entities::domains::ActiveModel {
    use sea_orm::ActiveValue::Set;
    temps_entities::domains::ActiveModel {
        superseded_at: Set(Some(chrono::Utc::now())),
        ..domain_row(name)
    }
}

/// The certificate copy of `row`, linked to it as every writer links one.
fn acme_certificate(
    row: &temps_entities::domains::Model,
) -> temps_entities::tls_acme_certificates::ActiveModel {
    use sea_orm::ActiveValue::Set;
    let name = row.domain.as_str();
    temps_entities::tls_acme_certificates::ActiveModel {
        domain_id: Set(Some(row.id)),
        domain: Set(name.to_string()),
        certificate: Set(format!("cert for {name}")),
        private_key: Set(format!("key for {name}")),
        expires_at: Set(chrono::Utc::now() + chrono::Duration::days(60)),
        issued_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
}

async fn row_exists(db: &DatabaseConnection, id: i32) -> bool {
    domains::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("query")
        .is_some()
}

async fn certificate_names(db: &DatabaseConnection) -> Vec<String> {
    let mut names: Vec<String> = temps_entities::tls_acme_certificates::Entity::find()
        .all(db)
        .await
        .expect("query")
        .into_iter()
        .map(|c| c.domain)
        .collect();
    names.sort();
    names
}

fn undo_result(ok: bool, kept: Option<&str>) -> UndoResult {
    let resource = RunResource::Certificate {
        domain: "myapp.example.com".into(),
        domain_id: None,
    };
    match (ok, kept) {
        (_, Some(why)) => UndoResult::kept(
            resource,
            "Kept the certificate record for myapp.example.com",
            why,
        ),
        (true, None) => UndoResult::done(resource, "Removed the certificate record"),
        (false, None) => UndoResult::failed(
            resource,
            "Removed the certificate record",
            "database is down",
        ),
    }
}

/// The resource undo stopped at is named once in the run's error, not
/// again among what else it could not remove.
#[test]
fn a_failed_stop_names_its_resource_once() {
    let why = "Temps could not read the A record for myapp.example.com.";
    let stopped = UndoOutcome {
        results: vec![UndoResult::failed(
            RunResource::Certificate {
                domain: "myapp.example.com".into(),
                domain_id: None,
            },
            "Could not undo the certificate record",
            why,
        )],
        stopped: Some(Stop::Failed(why.into())),
    };
    let settled = settle_undo(RunState::Succeeded, &stopped);
    assert_eq!(settled.error, Some(format!("Undo stopped: {why}")));
    assert!(!settled.undone);
}

/// A real service on its own database, with no network and no Docker
/// behind it: enough for undo and decide on journals that only touch
/// the database.
pub(in crate::reachability) async fn reachability_service(
    test_name: &str,
) -> Option<(temps_test_utils::TestDatabase, ReachabilityService)> {
    reachability_service_on(test_name, "127.0.0.1:0", None).await
}

/// The same, with the proxy listening at `address` and, for HTTPS, at
/// `tls_address`.
pub(super) async fn reachability_service_on(
    test_name: &str,
    address: &str,
    tls_address: Option<&str>,
) -> Option<(temps_test_utils::TestDatabase, ReachabilityService)> {
    let (test_db, domains) = domains_test_service(test_name).await?;
    let db = test_db.connection_arc();
    let server = temps_config::ServerConfig::new(
        address.to_string(),
        test_db.database_url.clone(),
        tls_address.map(str::to_string),
        None,
    )
    .expect("server config");
    let encryption = Arc::new(
        temps_core::EncryptionService::new("0123456789abcdef0123456789abcdef").expect("key"),
    );
    let dns_providers = Arc::new(temps_dns::DnsProviderService::new(
        db.clone(),
        encryption.clone(),
    ));
    let records = Arc::new(temps_dns::ManagedDnsRecordService::new(
        db.clone(),
        dns_providers.clone(),
        encryption.clone(),
    ));
    let deps = ReachabilityDeps {
        db: db.clone(),
        connectors: Arc::new(IngressConnectorService::new(
            db.clone(),
            encryption.clone(),
            dns_providers.clone(),
            records.clone(),
            Arc::new(temps_routes::CachedPeerTable::new(db.clone())),
        )),
        dns_providers,
        records,
        custom_domains: Arc::new(CustomDomainService::new(db.clone())),
        domains: Arc::new(domains),
        config: Arc::new(ConfigService::new(Arc::new(server), db.clone())),
        access: Arc::new(AccessProviderService::new(
            db.clone(),
            encryption,
            Arc::new(temps_routes::access_keys::AccessKeyService::new(db.clone())),
            temps_core::http_client::client(),
        )),
        public_address: Arc::new(NoPublicAddress),
    };
    Some((test_db, ReachabilityService::new(deps)))
}

/// A server behind a NAT: no public address, one on its own network.
struct NoPublicAddress;

/// What its network interface has.
pub(super) const INTERFACE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 20));

#[async_trait]
impl temps_core::server_public_address::ServerPublicAddress for NoPublicAddress {
    async fn detected_public_ip(&self) -> Option<IpAddr> {
        None
    }

    fn own_addresses(&self) -> Vec<IpAddr> {
        vec![INTERFACE]
    }
}

/// A project, an environment and a finished run on it, live at its
/// address, last changed two days ago.
async fn seed_run(
    db: &sea_orm::DatabaseConnection,
    state: RunState,
    journal: &[JournalEntry],
) -> reachability_runs::Model {
    let (project_id, environment_id) = seed_environment(db, "undo-timestamps").await;
    seed_run_in(db, project_id, environment_id, state, journal, None).await
}

/// A project named `slug` and its production environment.
pub(in crate::reachability) async fn seed_environment(
    db: &sea_orm::DatabaseConnection,
    slug: &str,
) -> (i32, i32) {
    use sea_orm::{ActiveModelTrait, Set};
    let now = Utc::now();
    let project = projects::ActiveModel {
        name: Set(slug.into()),
        repo_name: Set(slug.into()),
        repo_owner: Set("owner".into()),
        slug: Set(slug.into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".into()),
        main_branch: Set("main".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("project");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".into()),
        slug: Set("production".into()),
        subdomain: Set(format!("{slug}-production")),
        host: Set(String::new()),
        upstreams: Set(Default::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("environment");
    (project.id, environment.id)
}

/// A finished run on the environment, live at its address, last changed
/// two days ago, with `undo` as its earlier undo attempts.
async fn seed_run_in(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    state: RunState,
    journal: &[JournalEntry],
    undo: Option<Vec<UndoResult>>,
) -> reachability_runs::Model {
    use sea_orm::{ActiveModelTrait, Set};
    let then = Utc::now() - chrono::Duration::days(2);
    reachability_runs::ActiveModel {
        project_id: Set(Some(project_id)),
        environment_id: Set(Some(environment_id)),
        kind: Set("apply".into()),
        audience: Set("public".into()),
        address: Set(Some("myapp.example.com".into())),
        option: Set("direct".into()),
        plan_id: Set(None),
        state: Set(state.as_str().to_string()),
        steps: Set(serde_json::json!([])),
        journal: Set(serde_json::to_value(journal).expect("journal")),
        context: Set(serde_json::json!({})),
        undo: Set(undo.map(|u| serde_json::to_value(u).expect("undo"))),
        error: Set(None),
        live_url: Set(Some("https://myapp.example.com".into())),
        created_by: Set(None),
        created_at: Set(then),
        updated_at: Set(then),
        finished_at: Set(Some(then)),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("run")
}

async fn seed_custom_domain(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    domain: &str,
) -> project_custom_domains::Model {
    use sea_orm::{ActiveModelTrait, Set};
    let now = Utc::now();
    project_custom_domains::ActiveModel {
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        domain: Set(domain.into()),
        status: Set("active".into()),
        audience: Set("public".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("custom domain")
}

async fn custom_domain_exists(db: &sea_orm::DatabaseConnection, id: i32) -> bool {
    project_custom_domains::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("query")
        .is_some()
}

fn attached(id: i32, domain: &str) -> JournalEntry {
    done_entry(
        Intent::CustomDomain {
            domain: domain.into(),
            environment_id: 0,
        },
        RunResource::CustomDomain {
            id,
            domain: domain.into(),
        },
    )
}

/// Removal is selected by ownership: an ID proves which address the run
/// attached, not who owns it now. One moved to another
/// project since is kept, with why, and an unrelated address with
/// another ID is untouched.
#[tokio::test]
async fn undo_keeps_a_custom_domain_moved_to_another_project() {
    let Some((test_db, service)) =
        reachability_service("undo_keeps_a_custom_domain_moved_to_another_project").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-moved-from").await;
    let (other_project, other_environment) = seed_environment(db, "undo-moved-to").await;
    // Attached by the run, then reassigned (same ID) to another project.
    let moved = seed_custom_domain(db, other_project, other_environment, "moved.example.com").await;
    let unrelated = seed_custom_domain(db, project_id, environment_id, "other.example.com").await;
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[attached(moved.id, "moved.example.com")],
        None,
    )
    .await;

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    assert!(
        custom_domain_exists(db, moved.id).await,
        "the moved address was deleted"
    );
    assert!(
        custom_domain_exists(db, unrelated.id).await,
        "an unrelated address was deleted"
    );
    assert_eq!(attempt.results.len(), 1, "{:?}", attempt.results);
    assert!(attempt.results[0].ok);
    assert!(
        attempt.results[0]
            .kept
            .as_deref()
            .is_some_and(|why| why.contains("moved to another project")),
        "{:?}",
        attempt.results
    );
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
}

/// An address already gone when undo detaches it is settled as removed,
/// and another address with the same name is never touched.
#[tokio::test]
async fn undo_settles_an_address_that_was_removed_already() {
    let Some((test_db, service)) =
        reachability_service("undo_settles_an_address_that_was_removed_already").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-gone").await;
    let gone = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    project_custom_domains::Entity::delete_by_id(gone.id)
        .exec(db)
        .await
        .expect("delete");
    // Added again since, under the same name: a different address.
    let again = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[attached(gone.id, "myapp.example.com")],
        None,
    )
    .await;

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
    assert_eq!(attempt.results.len(), 1, "{:?}", attempt.results);
    assert!(attempt.results[0].ok && attempt.results[0].kept.is_none());
    assert!(attempt.results[0].label.contains("removed already"));
    assert!(custom_domain_exists(db, again.id).await);
}

/// An address renamed since the run attached it is no longer the one the
/// run made: undo keeps it, saying why.
#[tokio::test]
async fn undo_keeps_a_custom_domain_renamed_since() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undo_keeps_a_custom_domain_renamed_since").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-renamed").await;
    let made = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let mut renamed: project_custom_domains::ActiveModel = made.clone().into();
    renamed.domain = Set("shop.example.com".into());
    renamed.update(db).await.expect("rename");
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[attached(made.id, "myapp.example.com")],
        None,
    )
    .await;

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    assert!(
        custom_domain_exists(db, made.id).await,
        "the renamed address was deleted"
    );
    assert_eq!(attempt.results.len(), 1, "{:?}", attempt.results);
    assert!(
        attempt.results[0]
            .kept
            .as_deref()
            .is_some_and(|why| why.contains("renamed")),
        "{:?}",
        attempt.results
    );
}

/// An undo that read the paused run before a decision was recorded is
/// refused when it saves, and the decision stays.
#[tokio::test]
async fn an_undo_from_before_a_decision_never_overwrites_it() {
    let Some((test_db, service)) =
        reachability_service("an_undo_from_before_a_decision_never_overwrites_it").await
    else {
        return;
    };
    let decided = record_in_conflict();
    let key = decided.key.clone();
    let (_, other) = audience_in_conflict();
    let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[other, decided]).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );
    let stale = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    service
        .decide(
            project_id,
            environment_id,
            row.id,
            DecideRequest {
                key: key.clone(),
                decision: Decision::Keep,
            },
        )
        .await
        .expect("decide");
    let after_decision = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");

    let refused = service.undo_from(environment_id, stale).await;
    assert!(
        matches!(refused, Err(ReachabilityError::Conflict(_))),
        "{refused:?}"
    );
    let now = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(now, after_decision);
    let entry = record_of(&now)
        .journal
        .into_iter()
        .find(|e| e.key == key)
        .expect("the decided entry");
    assert_eq!(entry.undo_decision, Some(Decision::Keep));
}

/// An undo that waits on something pending (an agent taking a Serve
/// entry off) saves the run `recovering` with that journal, so if Temps
/// stops there the reconciler picks it up and settles it.
#[tokio::test]
async fn an_undo_left_waiting_is_picked_up_by_the_reconciler() {
    let Some((test_db, service)) =
        reachability_service("an_undo_left_waiting_is_picked_up_by_the_reconciler").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-waiting").await;
    let serve = serve_being_removed(72);
    let done = JournalEntry {
        state: JournalState::Done,
        deleting: false,
        ..serve.clone()
    };
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[done],
        None,
    )
    .await;
    let sink = UndoSink {
        db: test_db.connection_arc(),
        run_id: row.id,
        seen: Mutex::new((row.state.clone(), row.updated_at)),
    };
    // What undo saves before it stops to wait; Temps stops here.
    super::super::run::JournalSink::save_journal(&sink, &[serve])
        .await
        .expect("save");
    let waiting = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(waiting.state, RunState::Recovering.as_str());

    service.reconcile().await;
    let settled = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(
        settled.state,
        RunState::Undone.as_str(),
        "{:?}",
        settled.error
    );
}

/// A Serve entry on worker 9999 for `hostname`, applied by its agent.
async fn seed_serve_entry(
    db: &sea_orm::DatabaseConnection,
    address_id: &str,
    hostname: &str,
) -> tailnet_serve_entries::Model {
    use sea_orm::{ActiveModelTrait, Set};
    let now = Utc::now();
    tailnet_serve_entries::ActiveModel {
        node_id: Set(9_999),
        node_name: Set("homelab".into()),
        address_id: Set(address_id.into()),
        hostname: Set(hostname.into()),
        private_via: Set("tailscale_serve".into()),
        state: Set(tailnet_serve_entries::STATE_ACTIVE.into()),
        report: Set(Some(tailnet_serve_entries::REPORT_APPLIED.into())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("serve entry")
}

/// Run `run_id`'s reference to Serve entry `entry_id`.
async fn seed_serve_ref(db: &sea_orm::DatabaseConnection, entry_id: i32, run_id: i32) {
    use sea_orm::{ActiveModelTrait, Set};
    temps_entities::tailnet_serve_refs::ActiveModel {
        entry_id: Set(entry_id),
        run_id: Set(run_id),
        kind: Set("created".into()),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("serve reference");
}

/// The Serve entry `entry_id` a run made for `hostname`, done.
fn serve_made(entry_id: i32, address_id: &str, hostname: &str) -> JournalEntry {
    serve_made_on(9_999, entry_id, address_id, hostname)
}

/// The same, on worker `node_id`.
fn serve_made_on(node_id: i32, entry_id: i32, address_id: &str, hostname: &str) -> JournalEntry {
    done_entry(
        Intent::TailscaleServe {
            node_id,
            node_name: "homelab".into(),
            address_id: address_id.into(),
            hostname: hostname.into(),
            service: None,
        },
        RunResource::TailscaleServe {
            node_id,
            node_name: "homelab".into(),
            address_id: address_id.into(),
            hostname: hostname.into(),
            entry_id,
            created: true,
        },
    )
}

/// ADR 065 D4: an undo whose release of a shared Serve entry committed,
/// but whose journal save then failed, is retried: the retry still sees
/// the other setup that uses the entry, and keeps the address and who
/// it is for.
#[tokio::test]
async fn a_retried_undo_keeps_an_address_another_setup_still_serves() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("a_retried_undo_keeps_an_address_another_setup_still_serves").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-retried").await;
    let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let mut private: project_custom_domains::ActiveModel = domain.into();
    private.audience = Set(temps_entities::audience::PRIVATE.into());
    private.private_via = Set(Some("tailscale_serve".into()));
    let domain = private.update(db).await.expect("private");
    let address_id = format!("custom:{}", domain.id);
    let entry = seed_serve_entry(db, &address_id, "myapp.example.com").await;
    let (_, mut audience) = audience_in_conflict();
    audience.state = JournalState::Done;
    audience.conflict = None;
    let first = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[
            attached(domain.id, "myapp.example.com"),
            audience,
            serve_made(entry.id, &address_id, "myapp.example.com"),
        ],
        None,
    )
    .await;
    let other = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[],
        None,
    )
    .await;
    seed_serve_ref(db, entry.id, first.id).await;
    seed_serve_ref(db, entry.id, other.id).await;

    // The first undo released its reference; saving its journal failed.
    assert!(matches!(
        super::super::serve_entries::release(
            db,
            first.id,
            9_999,
            &address_id,
            Utc::now() - chrono::Duration::minutes(1)
        )
        .await
        .expect("release"),
        super::super::run::ServeRelease::Kept(_)
    ));
    let retried = service
        .undo(project_id, environment_id, first.id)
        .await
        .expect("retry");

    let kept = project_custom_domains::Entity::find_by_id(domain.id)
        .one(db)
        .await
        .expect("read")
        .expect("the shared address was deleted");
    assert_eq!(kept.audience, temps_entities::audience::PRIVATE);
    assert_eq!(kept.private_via.as_deref(), Some("tailscale_serve"));
    for result in &retried.results {
        assert!(result.ok && result.kept.is_some(), "{result:?}");
    }
    assert!(
        retried
            .results
            .iter()
            .any(|r| matches!(r.resource, RunResource::CustomDomain { .. })),
        "{:?}",
        retried.results
    );
}

/// An undo planned from a read taken before a resume finished removes
/// nothing: under its claim it reads the run again, finds it changed,
/// and is refused before touching anything.
#[tokio::test]
async fn an_undo_planned_before_a_resume_finished_removes_nothing() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("an_undo_planned_before_a_resume_finished_removes_nothing").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-stale").await;
    let made = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Waiting,
        &[attached(made.id, "myapp.example.com")],
        None,
    )
    .await;
    let stale = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    // A resume finishes between that read and the undo's claim.
    let mut resumed: reachability_runs::ActiveModel = row.into();
    resumed.state = Set(RunState::Succeeded.as_str().to_string());
    resumed.error = Set(None);
    resumed.updated_at = Set(Utc::now());
    let resumed = resumed.update(db).await.expect("resumed");

    let refused = service.undo_from(environment_id, stale).await;
    assert!(
        matches!(refused, Err(ReachabilityError::Conflict(_))),
        "{refused:?}"
    );
    assert!(
        custom_domain_exists(db, made.id).await,
        "the address was removed"
    );
    let now = service
        .find_run(project_id, environment_id, resumed.id)
        .await
        .expect("run");
    assert_eq!(now, resumed);
}

/// The reconciler never cuts in on an undo before its last save: the
/// undo holds its environment until then, so after it waited on an agent
/// (saving the run `recovering`) it still saves, and its results are
/// there to audit.
#[tokio::test]
async fn the_sweep_never_cuts_in_on_an_undo_before_its_last_save() {
    let Some((test_db, mut service)) =
        reachability_service("the_sweep_never_cuts_in_on_an_undo_before_its_last_save").await
    else {
        return;
    };
    let pause = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    service.before_undo_save = Some(pause.clone());
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-sweep").await;
    let entry = seed_serve_entry(db, "custom:50", "homelab.example.ts.net").await;
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[serve_made(entry.id, "custom:50", "homelab.example.ts.net")],
        None,
    )
    .await;
    seed_serve_ref(db, entry.id, row.id).await;

    let (undone, ()) = tokio::join!(service.undo(project_id, environment_id, row.id), async {
        pause.0.notified().await;
        service.reconcile().await;
        pause.1.notify_one();
    });
    let attempt = undone.expect("the undo saved");
    let saved = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(
        saved.state,
        RunState::Recovering.as_str(),
        "{:?}",
        saved.error
    );
    assert!(saved.undo.is_some());
    assert_eq!(attempt.run.state, RunState::Recovering);
}

/// An answer to a conflict never lands while undo is removing what the run
/// made: it is refused, undo saves what it did, and nothing is left for a
/// resume to carry on without the address.
#[tokio::test]
async fn an_answer_is_refused_while_undo_removes_the_address() {
    let Some((test_db, mut service)) =
        reachability_service("an_answer_is_refused_while_undo_removes_the_address").await
    else {
        return;
    };
    let pause = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    service.before_undo_save = Some(pause.clone());
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "answer-during-undo").await;
    let host = "myapp.example.com";
    let made = seed_custom_domain(db, project_id, environment_id, host).await;
    // The address is attached; its record changed before Temps wrote it.
    let record = Intent::DnsRecord {
        hostname: host.into(),
        label: "myapp".into(),
        record_type: "A".into(),
    };
    let conflict = JournalEntry {
        state: JournalState::Conflict,
        unwritten: true,
        conflict: Some("A 198.51.100.7".into()),
        ..JournalEntry::pending(record.key(0), record, Utc::now())
    };
    let key = conflict.key.clone();
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Conflict,
        &[
            done_entry(
                Intent::CustomDomain {
                    domain: host.into(),
                    environment_id,
                },
                RunResource::CustomDomain {
                    id: made.id,
                    domain: host.into(),
                },
            ),
            conflict,
        ],
        None,
    )
    .await;

    let (undone, answered) =
        tokio::join!(service.undo(project_id, environment_id, row.id), async {
            pause.0.notified().await;
            assert!(!custom_domain_exists(db, made.id).await);
            let answered = service
                .decide(
                    project_id,
                    environment_id,
                    row.id,
                    DecideRequest {
                        key: key.clone(),
                        decision: Decision::Overwrite,
                    },
                )
                .await;
            pause.1.notify_one();
            answered
        });
    assert!(
        matches!(&answered, Err(ReachabilityError::Conflict(why)) if why.contains("undo")),
        "{answered:?}"
    );
    let attempt = undone.expect("the undo saved");
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
    assert!(attempt.results.iter().any(|r| r.ok));
    let saved = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(saved.state, RunState::Undone.as_str());
}

/// The reconciler saves a recovery only over the version it read: an
/// undo or decision saved meanwhile stays as it was saved.
#[tokio::test]
async fn the_sweep_never_saves_over_a_run_changed_after_it_read_it() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("the_sweep_never_saves_over_a_run_changed_after_it_read_it").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "sweep-stale").await;
    let read = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Undoing,
        &[serve_being_removed(71)],
        Some(Vec::new()),
    )
    .await;
    let mut changed: reachability_runs::ActiveModel = read.clone().into();
    changed.state = Set(RunState::UndoPaused.as_str().to_string());
    changed.error = Set(Some("Undo stopped: saved by an undo".into()));
    changed.updated_at = Set(Utc::now());
    let changed = changed.update(db).await.expect("changed");

    service.recover(read).await;
    let now = service
        .find_run(project_id, environment_id, changed.id)
        .await
        .expect("run");
    assert_eq!(now, changed);
}

/// A resume planned from a read taken before an undo finished never
/// reopens the undone run: under its claim the switch to running is
/// made only over that read, so it is refused, and the undo's results
/// and the removed address stay as the undo left them.
#[tokio::test]
async fn a_resume_planned_before_an_undo_finished_never_reopens_it() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("a_resume_planned_before_an_undo_finished_never_reopens_it").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "resume-stale").await;
    let made = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Waiting,
        &[attached(made.id, "myapp.example.com")],
        None,
    )
    .await;
    let mut resumable: reachability_runs::ActiveModel = row.into();
    resumable.context = Set(serde_json::json!({
        "run_id": 0, // resume sets the run's own
        "project_id": project_id,
        "environment_id": environment_id,
        "environment_name": "production",
        "option": "direct_manual_dns",
        "address": "myapp.example.com",
        "steps": [],
        "tunnel": null,
        "new_tunnel": null,
        "direct": null,
        "acme_email": null,
    }));
    let row = resumable.update(db).await.expect("context");
    let stale = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");

    // An undo finishes between that read and the resume's claim.
    let removed = RunResource::CustomDomain {
        id: made.id,
        domain: "myapp.example.com".into(),
    };
    project_custom_domains::Entity::delete_by_id(made.id)
        .exec(db)
        .await
        .expect("removed");
    let mut undone: reachability_runs::ActiveModel = row.into();
    undone.state = Set(RunState::Undone.as_str().to_string());
    undone.journal = Set(serde_json::to_value(vec![JournalEntry {
        state: JournalState::Absent,
        ..attached(made.id, "myapp.example.com")
    }])
    .expect("journal"));
    undone.undo = Set(Some(
        serde_json::to_value(vec![UndoResult::done(removed, "Removed myapp.example.com")])
            .expect("undo"),
    ));
    undone.live_url = Set(None);
    undone.updated_at = Set(Utc::now());
    let undone = undone.update(db).await.expect("undone");

    let scope = service
        .scope(project_id, environment_id)
        .await
        .expect("scope");
    let refused = service
        .resume_from(&scope, stale, ResumeRequest::default())
        .await;
    assert!(
        matches!(refused, Err(ReachabilityError::Conflict(_))),
        "{refused:?}"
    );
    let now = service
        .find_run(project_id, environment_id, undone.id)
        .await
        .expect("run");
    assert_eq!(now, undone);
    assert!(!custom_domain_exists(db, made.id).await);
    let attached_again = project_custom_domains::Entity::find()
        .filter(project_custom_domains::Column::Domain.eq("myapp.example.com"))
        .count(db)
        .await
        .expect("count");
    assert_eq!(attached_again, 0);
}

/// ADR 065 D4: after the app moved, a second setup serves the same
/// address through the same Service from another worker. Undoing the
/// first, whose own worker's entry is gone, keeps the Service, and the
/// address with who it is for: the other worker still answers for it.
#[tokio::test]
async fn undo_keeps_an_address_another_worker_still_serves() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undo_keeps_an_address_another_worker_still_serves").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-moved").await;
    let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let mut private: project_custom_domains::ActiveModel = domain.into();
    private.audience = Set(temps_entities::audience::PRIVATE.into());
    private.private_via = Set(Some("tailscale_service".into()));
    private.private_service = Set(Some("svc:myapp".into()));
    let domain = private.update(db).await.expect("private");
    let address_id = format!("custom:{}", domain.id);
    // The second worker's entry, for the same address and Service.
    let now = Utc::now();
    let second_worker = tailnet_serve_entries::ActiveModel {
        node_id: Set(8_888),
        node_name: Set("worker-2".into()),
        address_id: Set(address_id.clone()),
        hostname: Set("myapp.example.com".into()),
        private_via: Set("tailscale_service".into()),
        service_name: Set(Some("svc:myapp".into())),
        tailnet: Set(Some("example.ts.net".into())),
        state: Set(tailnet_serve_entries::STATE_ACTIVE.into()),
        report: Set(Some(tailnet_serve_entries::REPORT_APPLIED.into())),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("second worker's entry");
    let (_, mut audience) = audience_in_conflict();
    audience.state = JournalState::Done;
    audience.conflict = None;
    let tailscale_service = done_entry(
        Intent::TailscaleService {
            tailnet: "example.ts.net".into(),
            name: "svc:myapp".into(),
            marker: "temps:install:1".into(),
        },
        RunResource::TailscaleService {
            tailnet: "example.ts.net".into(),
            name: "svc:myapp".into(),
            created: true,
            creator_run_id: 1,
            definition: ServiceDefinition::default(),
        },
    );
    // The first worker's entry was taken off and is gone.
    let first_worker = JournalEntry {
        state: JournalState::Absent,
        ..serve_made(999_999, &address_id, "myapp.example.com")
    };
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[
            attached(domain.id, "myapp.example.com"),
            audience,
            tailscale_service,
            first_worker,
        ],
        None,
    )
    .await;
    // The later setup that moved it there references that entry.
    let later = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[],
        None,
    )
    .await;
    seed_serve_ref(db, second_worker.id, later.id).await;

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    let kept = project_custom_domains::Entity::find_by_id(domain.id)
        .one(db)
        .await
        .expect("read")
        .expect("the address the second worker serves was deleted");
    assert_eq!(kept.audience, temps_entities::audience::PRIVATE);
    assert_eq!(kept.private_service.as_deref(), Some("svc:myapp"));
    for result in &attempt.results {
        assert!(result.ok && result.kept.is_some(), "{result:?}");
    }
    assert!(
        attempt
            .results
            .iter()
            .any(|r| matches!(r.resource, RunResource::CustomDomain { .. })),
        "{:?}",
        attempt.results
    );
}

/// A Serve entry `earlier` made the day before, on `node_id`, for
/// `hostname`: an earlier setup's.
async fn seed_earlier_setup(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    node_id: i32,
    address_id: &str,
    hostname: &str,
) -> tailnet_serve_entries::Model {
    use sea_orm::{ActiveModelTrait, Set};
    let earlier = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[],
        None,
    )
    .await;
    let mut entry: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, address_id, hostname).await.into();
    entry.node_id = Set(node_id);
    let entry = entry.update(db).await.expect("its worker");
    temps_entities::tailnet_serve_refs::ActiveModel {
        entry_id: Set(entry.id),
        run_id: Set(earlier.id),
        kind: Set("created".into()),
        created_at: Set(Utc::now() - chrono::Duration::days(1)),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("its reference");
    entry
}

/// A run started now, after the earlier setup, with `journal`.
async fn seed_run_started_now(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    journal: &[JournalEntry],
) -> reachability_runs::Model {
    use sea_orm::{ActiveModelTrait, Set};
    let row = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Failed,
        journal,
        None,
    )
    .await;
    let mut now: reachability_runs::ActiveModel = row.into();
    now.created_at = Set(Utc::now());
    now.update(db).await.expect("started now")
}

/// ADR 065 D6: an address an earlier setup serves only to listed
/// tailnet users, which a failed plan opened to the whole tailnet, gets
/// its list back when that plan is rolled back: an entry the earlier
/// setup made never keeps the address wider than it was.
#[tokio::test]
async fn undoing_a_plan_puts_back_who_an_earlier_setup_admitted() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undoing_a_plan_puts_back_who_an_earlier_setup_admitted").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-narrow").await;
    let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let address_id = format!("custom:{}", domain.id);
    seed_earlier_setup(
        db,
        project_id,
        environment_id,
        9_999,
        &address_id,
        "myapp.example.com",
    )
    .await;
    let listed = AddressAudience {
        audience: Audience::TailnetUsers,
        private_via: Some("tailscale_serve".into()),
        principals: vec![
            temps_core::tailnet::TailnetPrincipal::parse("alice@example.com").expect("login"),
        ],
        ..AddressAudience::default()
    };
    let whole_tailnet = AddressAudience {
        audience: Audience::Private,
        private_via: Some("tailscale_serve".into()),
        ..AddressAudience::default()
    };
    // What the failed plan left: the whole tailnet, no list.
    let mut opened: project_custom_domains::ActiveModel = domain.into();
    opened.audience = Set(temps_entities::audience::PRIVATE.into());
    opened.private_via = Set(Some("tailscale_serve".into()));
    opened.update(db).await.expect("opened");
    let audience = RunResource::AddressAudience {
        hostname: "myapp.example.com".into(),
        before: listed.clone(),
        after: whole_tailnet.clone(),
    };
    let row = seed_run_started_now(
        db,
        project_id,
        environment_id,
        &[done_entry(
            Intent::AddressAudience {
                hostname: "myapp.example.com".into(),
                before: listed.clone(),
                after: whole_tailnet,
            },
            audience.clone(),
        )],
    )
    .await;

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    let result = attempt
        .results
        .iter()
        .find(|r| r.resource == audience)
        .expect("the audience's result");
    assert!(result.ok && result.kept.is_none(), "{result:?}");
    let now = project_custom_domains::Entity::find_by_id(
        address_id
            .trim_start_matches("custom:")
            .parse::<i32>()
            .expect("id"),
    )
    .one(db)
    .await
    .expect("read")
    .expect("address");
    assert_eq!(now.audience, temps_entities::audience::TAILNET_USERS);
    assert_eq!(
        super::super::principals::load(db, &address_id)
            .await
            .expect("principals"),
        listed.principals
    );
}

/// Undoing a move to another worker, once that worker's entry is gone,
/// binds the address to the worker it had before, whose earlier setup
/// still serves it: never to the worker it moved to.
#[tokio::test]
async fn undoing_a_move_binds_the_address_to_its_earlier_worker() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undoing_a_move_binds_the_address_to_its_earlier_worker").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-move").await;
    let first = seed_worker(db, "worker-1", "10.100.0.11").await;
    let second = seed_worker(db, "worker-2", "10.100.0.12").await;
    worker_says(db, first.id, &able_to_serve(), 0).await;
    worker_says(db, second.id, &able_to_serve(), 0).await;
    let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let address_id = format!("custom:{}", domain.id);
    seed_earlier_setup(
        db,
        project_id,
        environment_id,
        first.id,
        &address_id,
        "myapp.example.com",
    )
    .await;
    let on = |node: i32| AddressAudience {
        audience: Audience::Private,
        private_via: Some("tailscale_serve".into()),
        private_node_id: Some(node),
        ..AddressAudience::default()
    };
    // Moved to the second worker.
    let mut moved: project_custom_domains::ActiveModel = domain.clone().into();
    moved.audience = Set(temps_entities::audience::PRIVATE.into());
    moved.private_via = Set(Some("tailscale_serve".into()));
    moved.private_node_id = Set(Some(second.id));
    moved.update(db).await.expect("moved");
    let audience = RunResource::AddressAudience {
        hostname: "myapp.example.com".into(),
        before: on(first.id),
        after: on(second.id),
    };
    // The second worker's entry was taken off and is gone.
    let second_worker = JournalEntry {
        state: JournalState::Absent,
        ..serve_made(999_999, &address_id, "myapp.example.com")
    };
    let row = seed_run_started_now(
        db,
        project_id,
        environment_id,
        &[
            done_entry(
                Intent::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: on(first.id),
                    after: on(second.id),
                },
                audience.clone(),
            ),
            second_worker,
        ],
    )
    .await;

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    let result = attempt
        .results
        .iter()
        .find(|r| r.resource == audience)
        .expect("the audience's result");
    assert!(result.ok && result.kept.is_none(), "{result:?}");
    let now = project_custom_domains::Entity::find_by_id(domain.id)
        .one(db)
        .await
        .expect("read")
        .expect("address");
    assert_eq!(now.private_node_id, Some(first.id));
}

/// A move from worker A to B that paused before changing anything: while
/// it waited, another setup started using A's entry. Resumed, the move
/// bound the address to B. That setup came before the move changed the
/// address, so it does not depend on the move: undo binds the address
/// back to A, judging by when the move changed it, never by when the run
/// was created.
#[tokio::test]
async fn undoing_a_resumed_move_puts_back_a_binding_a_setup_from_its_pause_uses() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service(
        "undoing_a_resumed_move_puts_back_a_binding_a_setup_from_its_pause_uses",
    )
    .await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-resumed").await;
    let first = seed_worker(db, "worker-1", "10.100.0.11").await;
    let second = seed_worker(db, "worker-2", "10.100.0.12").await;
    worker_says(db, first.id, &able_to_serve(), 0).await;
    worker_says(db, second.id, &able_to_serve(), 0).await;
    let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let address_id = format!("custom:{}", domain.id);
    let on_first = seed_earlier_setup(
        db,
        project_id,
        environment_id,
        first.id,
        &address_id,
        "myapp.example.com",
    )
    .await;
    let on = |node: i32| AddressAudience {
        audience: Audience::Private,
        private_via: Some("tailscale_serve".into()),
        private_node_id: Some(node),
        ..AddressAudience::default()
    };
    // The move to the second worker, resumed an hour ago.
    let mut moved: project_custom_domains::ActiveModel = domain.clone().into();
    moved.audience = Set(temps_entities::audience::PRIVATE.into());
    moved.private_via = Set(Some("tailscale_serve".into()));
    moved.private_node_id = Set(Some(second.id));
    moved.update(db).await.expect("moved");
    let mut on_second: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &address_id, "myapp.example.com")
            .await
            .into();
    on_second.node_id = Set(second.id);
    on_second.report = Set(Some(tailnet_serve_entries::REPORT_CONFLICT.into()));
    let on_second = on_second.update(db).await.expect("its worker");
    let changed = Utc::now() - chrono::Duration::hours(1);
    let at = |entry: JournalEntry| JournalEntry {
        at: changed,
        pending_since: Some(changed),
        ..entry
    };
    let audience = RunResource::AddressAudience {
        hostname: "myapp.example.com".into(),
        before: on(first.id),
        after: on(second.id),
    };
    let row = seed_run_started_now(
        db,
        project_id,
        environment_id,
        &[
            at(done_entry(
                Intent::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: on(first.id),
                    after: on(second.id),
                },
                audience.clone(),
            )),
            at(serve_made_on(
                second.id,
                on_second.id,
                &address_id,
                "myapp.example.com",
            )),
        ],
    )
    .await;
    // Created three hours ago, before it paused.
    let mut created: reachability_runs::ActiveModel = row.into();
    created.created_at = Set(Utc::now() - chrono::Duration::hours(3));
    let row = created.update(db).await.expect("created earlier");
    seed_serve_ref(db, on_second.id, row.id).await;
    // Another setup started using the first worker's entry while the
    // move waited: two hours ago.
    let during = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[],
        None,
    )
    .await;
    temps_entities::tailnet_serve_refs::ActiveModel {
        entry_id: Set(on_first.id),
        run_id: Set(during.id),
        kind: Set("found".into()),
        created_at: Set(Utc::now() - chrono::Duration::hours(2)),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("its reference");

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    let result = attempt
        .results
        .iter()
        .find(|r| r.resource == audience)
        .expect("the audience's result");
    assert!(result.ok && result.kept.is_none(), "{result:?}");
    let now = project_custom_domains::Entity::find_by_id(domain.id)
        .one(db)
        .await
        .expect("read")
        .expect("address");
    assert_eq!(now.private_node_id, Some(first.id));
}

/// A hostname project A attached and lost (deleted), then project B
/// attached and serves through Serve on its own worker. Undoing A's run
/// is about A's address only: it never reports A's gone address as kept
/// for B's setup, nor names B's worker to A's readers.
#[tokio::test]
async fn undoing_a_run_never_reports_another_projects_setup_on_a_reused_hostname() {
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};
    let Some((test_db, service)) = reachability_service(
        "undoing_a_run_never_reports_another_projects_setup_on_a_reused_hostname",
    )
    .await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_a, environment_a) = seed_environment(db, "reused-a").await;
    let (project_b, environment_b) = seed_environment(db, "reused-b").await;
    let theirs = seed_worker(db, "their-worker", "10.100.0.21").await;
    let gone = seed_custom_domain(db, project_a, environment_a, "myapp.example.com").await;
    project_custom_domains::Entity::delete_by_id(gone.id)
        .exec(db)
        .await
        .expect("A's address deleted");
    let taken = seed_custom_domain(db, project_b, environment_b, "myapp.example.com").await;
    let mut entry: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &format!("custom:{}", taken.id), "myapp.example.com")
            .await
            .into();
    entry.node_id = Set(theirs.id);
    entry.node_name = Set("their-worker".into());
    let entry = entry.update(db).await.expect("their entry");
    let their_run = seed_run_in(db, project_b, environment_b, RunState::Succeeded, &[], None).await;
    let changed = Utc::now() - chrono::Duration::hours(1);
    let row = seed_run_started_now(
        db,
        project_a,
        environment_a,
        &[JournalEntry {
            at: changed,
            pending_since: Some(changed),
            ..attached(gone.id, "myapp.example.com")
        }],
    )
    .await;
    // B set its address up after A's run changed A's.
    seed_serve_ref(db, entry.id, their_run.id).await;

    let attempt = service
        .undo(project_a, environment_a, row.id)
        .await
        .expect("undo");
    for result in &attempt.results {
        assert!(result.kept.is_none(), "{result:?}");
        let shown = format!("{result:?}");
        assert!(!shown.contains("their-worker"), "{shown}");
    }
    let stored = reachability_runs::Entity::find_by_id(row.id)
        .one(db)
        .await
        .expect("read")
        .expect("run");
    let stored = format!("{:?} {:?}", stored.undo, stored.error);
    assert!(!stored.contains("their-worker"), "{stored}");
    // B's address and its entry are untouched.
    assert!(project_custom_domains::Entity::find_by_id(taken.id)
        .one(db)
        .await
        .expect("read")
        .is_some());
    assert!(tailnet_serve_entries::Entity::find_by_id(entry.id)
        .one(db)
        .await
        .expect("read")
        .is_some());
}

/// A hostname project A attached, then reassigned to project B (the same
/// row, so the same id A's journal names), which serves it through
/// Serve on its own worker. Undoing A's run finds the address moved:
/// B's setup is never consulted, and nothing about it (its worker, its
/// Serve entry) reaches A's results, error or audit.
#[tokio::test]
async fn undoing_a_run_finds_a_reassigned_address_moved_and_never_names_its_new_setup() {
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};
    let Some((test_db, service)) = reachability_service(
        "undoing_a_run_finds_a_reassigned_address_moved_and_never_names_its_new_setup",
    )
    .await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_a, environment_a) = seed_environment(db, "moved-a").await;
    let (project_b, environment_b) = seed_environment(db, "moved-b").await;
    let theirs = seed_worker(db, "their-worker", "10.100.0.21").await;
    let address = seed_custom_domain(db, project_a, environment_a, "myapp.example.com").await;
    let changed = Utc::now() - chrono::Duration::hours(1);
    let row = seed_run_started_now(
        db,
        project_a,
        environment_a,
        &[JournalEntry {
            at: changed,
            pending_since: Some(changed),
            ..attached(address.id, "myapp.example.com")
        }],
    )
    .await;
    // Reassigned to B: the same row, the same id.
    let mut moved: project_custom_domains::ActiveModel = address.clone().into();
    moved.project_id = Set(project_b);
    moved.environment_id = Set(environment_b);
    moved.update(db).await.expect("reassigned to B");
    let mut entry: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &format!("custom:{}", address.id), "myapp.example.com")
            .await
            .into();
    entry.node_id = Set(theirs.id);
    entry.node_name = Set("their-worker".into());
    let entry = entry.update(db).await.expect("their entry");
    let their_run = seed_run_in(db, project_b, environment_b, RunState::Succeeded, &[], None).await;
    // B set it up after A's run changed it.
    seed_serve_ref(db, entry.id, their_run.id).await;

    let attempt = service
        .undo(project_a, environment_a, row.id)
        .await
        .expect("undo");
    let domain = attempt
        .results
        .iter()
        .find(|r| matches!(r.resource, RunResource::CustomDomain { .. }))
        .expect("the address's result");
    assert_eq!(
        domain.kept.as_deref(),
        Some(super::super::run::ADDRESS_MOVED),
        "{domain:?}"
    );
    for result in &attempt.results {
        let shown = format!("{result:?}");
        assert!(!shown.contains("their-worker"), "{shown}");
    }
    let stored = reachability_runs::Entity::find_by_id(row.id)
        .one(db)
        .await
        .expect("read")
        .expect("run");
    let stored = format!("{:?} {:?}", stored.undo, stored.error);
    assert!(!stored.contains("their-worker"), "{stored}");
    // B's address and its entry are untouched.
    let now = project_custom_domains::Entity::find_by_id(address.id)
        .one(db)
        .await
        .expect("read")
        .expect("B's address");
    assert_eq!(
        (now.project_id, now.environment_id),
        (project_b, environment_b)
    );
    assert!(tailnet_serve_entries::Entity::find_by_id(entry.id)
        .one(db)
        .await
        .expect("read")
        .is_some());
}

/// A private or tailnet address is inserted already restricted: a run
/// that stops right after the insert, before its journal records the
/// row, leaves no public route behind. A tailnet row is inserted with
/// nobody on its list, so it admits nobody until its list is written.
#[tokio::test]
async fn an_address_attached_private_is_never_left_public() {
    use sea_orm::EntityTrait;
    let Some((test_db, service)) =
        reachability_service("an_address_attached_private_is_never_left_public").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "attach-private").await;
    let worker = seed_worker(db, "private-worker", "10.100.0.31").await;
    let ops = service.ops(Some(project_id), Some(environment_id));
    let private = AddressAudience {
        audience: Audience::Private,
        network_range: Some("100.64.0.0/10".into()),
        private_node_id: Some(worker.id),
        private_listener: Some("100.101.102.103".into()),
        ..AddressAudience::default()
    };
    let tailnet = AddressAudience {
        audience: Audience::TailnetUsers,
        ..private.clone()
    };
    for (host, audience, stored) in [
        (
            "private.example.com",
            &private,
            temps_entities::audience::PRIVATE,
        ),
        (
            "tailnet.example.com",
            &tailnet,
            temps_entities::audience::TAILNET_USERS,
        ),
    ] {
        // The run stops here: nothing else is written.
        let id = ops
            .attach_domain(project_id, environment_id, host, Some(audience))
            .await
            .expect("attached");
        let row = project_custom_domains::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.audience, stored, "{host}");
        assert_eq!(row.private_range.as_deref(), Some("100.64.0.0/10"));
        assert_eq!(row.private_node_id, Some(worker.id));
        assert!(
            super::super::principals::load(db, &private_address_id(true, id))
                .await
                .expect("principals")
                .is_empty(),
            "{host}"
        );
    }
}

/// A worker node named `name` at `ip`.
async fn seed_worker(db: &sea_orm::DatabaseConnection, name: &str, ip: &str) -> nodes::Model {
    use sea_orm::{ActiveModelTrait, Set};
    nodes::ActiveModel {
        name: Set(name.to_string()),
        token_hash: Set("unused".to_string()),
        address: Set(format!("https://{ip}:3100")),
        private_address: Set(ip.to_string()),
        role: Set("worker".to_string()),
        status: Set("online".to_string()),
        labels: Set(serde_json::json!({})),
        capacity: Set(serde_json::json!({})),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("worker")
}

/// What the agent of a worker that can serve reports of its Tailscale.
fn able_to_serve() -> temps_core::tailnet::TailscaleReport {
    temps_core::tailnet::TailscaleReport {
        consent: true,
        root: true,
        state: temps_core::tailnet::TailscaleState::Ready,
        backend_state: Some("Running".into()),
        dns_name: Some("worker.example.ts.net".into()),
        magic_dns: true,
        cert_domains: vec!["worker.example.ts.net".into()],
        ..Default::default()
    }
}

/// Worker `node_id`'s last report, received `minutes_ago`.
async fn worker_says(
    db: &sea_orm::DatabaseConnection,
    node_id: i32,
    report: &temps_core::tailnet::TailscaleReport,
    minutes_ago: i64,
) {
    use sea_orm::{ActiveModelTrait, Set};
    node_public_ingress::Entity::delete_by_id(node_id)
        .exec(db)
        .await
        .expect("the report before");
    let at = Utc::now() - chrono::Duration::minutes(minutes_ago);
    node_public_ingress::ActiveModel {
        node_id: Set(node_id),
        http_port: Set(80),
        https_port: Set(443),
        tailscale: Set(Some(serde_json::to_value(report).expect("report"))),
        created_at: Set(at),
        updated_at: Set(at),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("report");
}

/// ADR 065 D4: a Serve address moved from worker A to B, then back to A.
/// Undoing the move to B first takes B's entry away; undoing the move
/// back then keeps the address on A, which still serves it, instead of
/// binding it to B, where it would answer nowhere.
#[tokio::test]
async fn undoing_a_move_back_never_binds_to_a_worker_gone_since() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undoing_a_move_back_never_binds_to_a_worker_gone_since").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-move-back").await;
    let a = seed_worker(db, "worker-a", "10.100.0.21").await;
    let b = seed_worker(db, "worker-b", "10.100.0.22").await;
    worker_says(db, a.id, &able_to_serve(), 0).await;
    worker_says(db, b.id, &able_to_serve(), 0).await;
    let host = "myapp.example.com";
    let domain = seed_custom_domain(db, project_id, environment_id, host).await;
    let address_id = format!("custom:{}", domain.id);
    let on = |node: i32| AddressAudience {
        audience: Audience::Private,
        private_via: Some("tailscale_serve".into()),
        private_node_id: Some(node),
        ..AddressAudience::default()
    };
    let moved = |before: i32, after: i32| {
        done_entry(
            Intent::AddressAudience {
                hostname: host.into(),
                before: on(before),
                after: on(after),
            },
            RunResource::AddressAudience {
                hostname: host.into(),
                before: on(before),
                after: on(after),
            },
        )
    };
    let started = |row: reachability_runs::Model, hours: i64| async move {
        let mut at: reachability_runs::ActiveModel = row.into();
        at.created_at = Set(Utc::now() - chrono::Duration::hours(hours));
        at.update(db).await.expect("started")
    };
    let reference = |entry_id: i32, run_id: i32, minutes: i64| async move {
        temps_entities::tailnet_serve_refs::ActiveModel {
            entry_id: Set(entry_id),
            run_id: Set(run_id),
            kind: Set("created".into()),
            created_at: Set(Utc::now() - chrono::Duration::minutes(minutes)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("reference");
    };
    // The first setup, on A.
    let a_entry = seed_earlier_setup(db, project_id, environment_id, a.id, &address_id, host).await;
    // The move to B, with B's own entry (its agent wrote nothing, so
    // releasing it removes it at once).
    let mut b_entry: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &address_id, host).await.into();
    b_entry.node_id = Set(b.id);
    b_entry.report = Set(Some(tailnet_serve_entries::REPORT_CONFLICT.into()));
    let b_entry = b_entry.update(db).await.expect("B's entry");
    let to_b = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[
            moved(a.id, b.id),
            serve_made_on(b.id, b_entry.id, &address_id, host),
        ],
        None,
    )
    .await;
    let to_b = started(to_b, 12).await;
    reference(b_entry.id, to_b.id, 11 * 60).await;
    // The move back to A, joining A's entry.
    let back = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[
            moved(b.id, a.id),
            serve_made_on(a.id, a_entry.id, &address_id, host),
        ],
        None,
    )
    .await;
    let back = started(back, 1).await;
    reference(a_entry.id, back.id, 30).await;
    let mut now_on_a: project_custom_domains::ActiveModel = domain.clone().into();
    now_on_a.audience = Set(temps_entities::audience::PRIVATE.into());
    now_on_a.private_via = Set(Some("tailscale_serve".into()));
    now_on_a.private_node_id = Set(Some(a.id));
    now_on_a.update(db).await.expect("on A");

    let first = service
        .undo(project_id, environment_id, to_b.id)
        .await
        .expect("undo the move to B");
    assert!(
        tailnet_serve_entries::Entity::find_by_id(b_entry.id)
            .one(db)
            .await
            .expect("read")
            .is_none(),
        "{:?} {:?}",
        first.run.error,
        first.results
    );
    let attempt = service
        .undo(project_id, environment_id, back.id)
        .await
        .expect("undo the move back");

    let now = project_custom_domains::Entity::find_by_id(domain.id)
        .one(db)
        .await
        .expect("read")
        .expect("address");
    assert_eq!(now.private_node_id, Some(a.id), "{:?}", attempt.results);
    let audience = attempt
        .results
        .iter()
        .find(|r| matches!(r.resource, RunResource::AddressAudience { .. }))
        .expect("the audience's result");
    assert_eq!(
        audience.kept.as_deref(),
        Some(super::super::run::EARLIER_WORKER_GONE),
        "{audience:?}"
    );
    // A still serves it, so it still routes there.
    let a_now = tailnet_serve_entries::Entity::find_by_id(a_entry.id)
        .one(db)
        .await
        .expect("read")
        .expect("A's entry");
    assert_eq!(a_now.state, tailnet_serve_entries::STATE_ACTIVE);
}

/// Of two answers to the same conflict made from the same read, only the
/// first counts: the second is refused and changes nothing.
#[tokio::test]
async fn a_second_answer_from_the_same_read_is_refused() {
    let Some((test_db, service)) =
        reachability_service("a_second_answer_from_the_same_read_is_refused").await
    else {
        return;
    };
    // An audience changed since: keeping it settles the undo; restoring
    // it would put the run's `before` back.
    let (_, conflict) = audience_in_conflict();
    let key = conflict.key.clone();
    let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );
    let read = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");

    service
        .decide_from(
            project_id,
            environment_id,
            read.clone(),
            DecideRequest {
                key: key.clone(),
                decision: Decision::Keep,
            },
        )
        .await
        .expect("the first answer");
    let after_first = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    let second = service
        .decide_from(
            project_id,
            environment_id,
            read,
            DecideRequest {
                key,
                decision: Decision::Overwrite,
            },
        )
        .await;
    assert!(
        matches!(second, Err(ReachabilityError::Conflict(_))),
        "{second:?}"
    );
    let after_second = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(after_second, after_first);
}

/// A `keep` while undoing is reported as kept, in the run and in what
/// the undo it carries on did.
#[tokio::test]
async fn a_keep_decision_reports_what_it_kept() {
    let Some((test_db, service)) =
        reachability_service("a_keep_decision_reports_what_it_kept").await
    else {
        return;
    };
    let conflict = record_in_conflict();
    let key = conflict.key.clone();
    let record = conflict.resource.clone().expect("resource");
    let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );

    let decided = service
        .decide(
            project_id,
            environment_id,
            row.id,
            DecideRequest {
                key,
                decision: Decision::Keep,
            },
        )
        .await
        .expect("decide");
    let results = decided.undo.expect("what the decision settled");
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].resource, record);
    assert_eq!(
        results[0].kept.as_deref(),
        Some("you chose to keep it as it is")
    );
    assert_eq!(decided.run.undo, results);
}

/// A restore while undoing is authorized as what it sets in motion: the
/// audience it puts back is among what undo would then undo.
#[tokio::test]
async fn a_restore_is_authorized_as_what_undo_then_undoes() {
    let Some((test_db, service)) =
        reachability_service("a_restore_is_authorized_as_what_undo_then_undoes").await
    else {
        return;
    };
    let (audience, conflict) = audience_in_conflict();
    let key = conflict.key.clone();
    let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );
    let request = |decision| DecideRequest {
        key: key.clone(),
        decision,
    };

    let restore = service
        .undo_pending_after(&row, &request(Decision::Overwrite))
        .expect("pending");
    assert_eq!(restore, vec![audience]);
    let keep = service
        .undo_pending_after(&row, &request(Decision::Keep))
        .expect("pending");
    assert!(keep.is_empty(), "{keep:?}");
    // Only worked out: nothing was decided.
    let unchanged = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(unchanged.state, RunState::UndoPaused.as_str());
}

/// An address the run made private, made signed-in by someone since:
/// restoring it while undoing makes it public again.
fn audience_in_conflict() -> (RunResource, JournalEntry) {
    let private = AddressAudience {
        audience: Audience::Private,
        private_node_id: Some(2),
        private_via: Some("tailscale_serve".into()),
        ..AddressAudience::default()
    };
    let audience = RunResource::AddressAudience {
        hostname: "myapp.example.com".into(),
        before: AddressAudience::public(),
        after: private.clone(),
    };
    let intent = Intent::AddressAudience {
        hostname: "myapp.example.com".into(),
        before: AddressAudience::public(),
        after: private,
    };
    let conflict = JournalEntry {
        state: JournalState::Conflict,
        conflict: Some("it is now signed in".into()),
        resource: Some(audience.clone()),
        ..JournalEntry::pending(intent.key(0), intent, Utc::now())
    };
    (audience, conflict)
}

/// An address on worker B, moved there from worker A by a run whose
/// reference to B's Serve entry, which B's agent applied, is the last.
async fn seed_move_to_b(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    environment_id: i32,
    host: &str,
) -> SeededMove {
    use sea_orm::{ActiveModelTrait, Set};
    let a = seed_worker(db, "worker-a", "10.100.0.31").await;
    let b = seed_worker(db, "worker-b", "10.100.0.32").await;
    worker_says(db, a.id, &able_to_serve(), 0).await;
    worker_says(db, b.id, &able_to_serve(), 0).await;
    let domain = seed_custom_domain(db, project_id, environment_id, host).await;
    let address_id = format!("custom:{}", domain.id);
    let on = |node: i32| AddressAudience {
        audience: Audience::Private,
        private_via: Some("tailscale_serve".into()),
        private_node_id: Some(node),
        ..AddressAudience::default()
    };
    let mut bound: project_custom_domains::ActiveModel = domain.clone().into();
    bound.audience = Set(temps_entities::audience::PRIVATE.into());
    bound.private_via = Set(Some("tailscale_serve".into()));
    bound.private_node_id = Set(Some(b.id));
    bound.update(db).await.expect("on B");
    let mut entry: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &address_id, host).await.into();
    entry.node_id = Set(b.id);
    let entry = entry.update(db).await.expect("B's entry");
    let run = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[
            done_entry(
                Intent::AddressAudience {
                    hostname: host.into(),
                    before: on(a.id),
                    after: on(b.id),
                },
                RunResource::AddressAudience {
                    hostname: host.into(),
                    before: on(a.id),
                    after: on(b.id),
                },
            ),
            serve_made_on(b.id, entry.id, &address_id, host),
        ],
        None,
    )
    .await;
    seed_serve_ref(db, entry.id, run.id).await;
    SeededMove {
        a,
        b,
        domain,
        address_id,
        entry,
        run,
    }
}

struct SeededMove {
    a: nodes::Model,
    b: nodes::Model,
    domain: project_custom_domains::Model,
    address_id: String,
    entry: tailnet_serve_entries::Model,
    run: reachability_runs::Model,
}

async fn serve_entry_state(db: &sea_orm::DatabaseConnection, id: i32) -> Option<String> {
    tailnet_serve_entries::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("read")
        .map(|entry| entry.state)
}

/// The agent took a `removing` entry off its worker and reported it.
async fn agent_removes(db: &sea_orm::DatabaseConnection, id: i32) {
    assert_eq!(
        serve_entry_state(db, id).await.as_deref(),
        Some(tailnet_serve_entries::STATE_REMOVING)
    );
    tailnet_serve_entries::Entity::delete_by_id(id)
        .exec(db)
        .await
        .expect("removed");
}

/// Undoing `run` stops before Serve entry `entry_id` goes, however often
/// it is tried, and leaves `domain_id` bound to worker `node_id`.
async fn undo_leaves_the_entry(
    db: &sea_orm::DatabaseConnection,
    service: &ReachabilityService,
    run: &reachability_runs::Model,
    entry_id: i32,
    domain_id: i32,
    node_id: i32,
) {
    for _ in 0..2 {
        let attempt = service
            .undo(
                run.project_id.expect("project"),
                run.environment_id.expect("environment"),
                run.id,
            )
            .await
            .expect("undo answers");
        let error = attempt.run.error.expect("why it stopped");
        assert!(error.contains("it would answer nowhere"), "{error}");
        assert_eq!(
            serve_entry_state(db, entry_id).await.as_deref(),
            Some(tailnet_serve_entries::STATE_ACTIVE),
            "the last entry was taken off"
        );
    }
    let now = project_custom_domains::Entity::find_by_id(domain_id)
        .one(db)
        .await
        .expect("read")
        .expect("address");
    assert_eq!(now.private_node_id, Some(node_id));
}

/// Two setups undone oldest first: the first left the address to the move
/// to worker B, so B's is the last entry serving it. Undoing the move
/// leaves B serving it and says why; once the address is removed, undo
/// again finishes.
#[tokio::test]
async fn undoing_a_move_after_its_first_setup_never_strands_the_address() {
    let Some((test_db, service)) =
        reachability_service("undoing_a_move_after_its_first_setup").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-last-move").await;
    let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
    let (run, entry) = (&seeded.run, &seeded.entry);
    undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;

    project_custom_domains::Entity::delete_by_id(seeded.domain.id)
        .exec(db)
        .await
        .expect("remove the address");
    service
        .undo(project_id, environment_id, run.id)
        .await
        .expect("undo");
    agent_removes(db, entry.id).await;
    service.reconcile().await;
    let attempt = service
        .undo(project_id, environment_id, run.id)
        .await
        .expect("undo the rest");
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
}

/// Worker A still has an active Serve entry for an address moved to B,
/// but does not serve it: its agent reported a conflict or an error, or
/// has not reported, or its last report says Serve is not ready or is too
/// old to tell, or A is offline or left the cluster. Undoing the move
/// never counts on it, so B keeps the only working entry. Applied on a
/// worker that is up and able to serve, it does count.
#[tokio::test]
async fn undo_counts_only_a_worker_that_really_serves_the_address() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undo_counts_only_a_worker_that_really_serves").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-fallback").await;
    let host = "myapp.example.com";
    let seeded = seed_move_to_b(db, project_id, environment_id, host).await;
    let mut on_a: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &seeded.address_id, host).await.into();
    on_a.node_id = Set(seeded.a.id);
    let on_a = on_a.update(db).await.expect("A's entry");
    let report = |report: Option<&str>| {
        let mut row: tailnet_serve_entries::ActiveModel = on_a.clone().into();
        row.report = Set(report.map(str::to_string));
        row
    };
    let (run, entry) = (&seeded.run, &seeded.entry);
    let serves = || async {
        super::super::serve_entries::serving_entry(db, seeded.a.id, host, Utc::now())
            .await
            .expect("read")
            .is_some()
    };

    for said in [
        Some(tailnet_serve_entries::REPORT_CONFLICT),
        Some(tailnet_serve_entries::REPORT_ERROR),
        None,
    ] {
        report(said).update(db).await.expect("report");
        assert!(!serves().await, "{said:?}");
        undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
    }

    report(Some(tailnet_serve_entries::REPORT_APPLIED))
        .update(db)
        .await
        .expect("applied");
    assert!(serves().await);

    // What A's agent last said of the machine's Tailscale, and when.
    let stopped = temps_core::tailnet::TailscaleReport {
        backend_state: Some("Stopped".into()),
        ..able_to_serve()
    };
    for (facts, minutes_ago, why) in [
        (stopped, 0, "Tailscale is stopped there"),
        (able_to_serve(), 21, "the report is too old to tell"),
    ] {
        worker_says(db, seeded.a.id, &facts, minutes_ago).await;
        assert!(!serves().await, "{why}");
        undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
    }
    node_public_ingress::Entity::delete_by_id(seeded.a.id)
        .exec(db)
        .await
        .expect("no report");
    assert!(!serves().await, "it never said it can serve");
    worker_says(db, seeded.a.id, &able_to_serve(), 0).await;
    assert!(serves().await);

    // Applied, but the agent refuses its requests: Funnel is on for the name.
    let funnel_on = |entry_id: i32| temps_core::tailnet::TailscaleReport {
        entries: vec![temps_core::tailnet::ServeEntryReport {
            entry_id,
            address_id: seeded.address_id.clone(),
            outcome: temps_core::tailnet::ServeOutcome::Applied,
            etag: None,
            detail: None,
            funnel: true,
        }],
        ..able_to_serve()
    };
    worker_says(db, seeded.a.id, &funnel_on(on_a.id), 0).await;
    assert!(!serves().await, "Funnel is on for this name");
    undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
    worker_says(db, seeded.a.id, &funnel_on(on_a.id + 1_000), 0).await;
    assert!(serves().await, "Funnel is on for another entry's name");
    worker_says(db, seeded.a.id, &able_to_serve(), 0).await;

    // Offline at once, long before its last report is too old.
    let with_status = |status: &str| {
        let mut row: nodes::ActiveModel = seeded.a.clone().into();
        row.status = Set(status.into());
        row
    };
    with_status("offline").update(db).await.expect("offline");
    assert!(!serves().await, "A is offline");
    undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
    with_status("active").update(db).await.expect("back");
    assert!(serves().await);

    nodes::Entity::delete_by_id(seeded.a.id)
        .exec(db)
        .await
        .expect("A leaves the cluster");
    assert_eq!(
        serve_entry_state(db, on_a.id).await.as_deref(),
        Some(tailnet_serve_entries::STATE_ACTIVE),
        "A's entry outlives it"
    );
    assert!(!serves().await);
    undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
}

/// Two setups of one address on the same worker, undone oldest first.
/// The first attached the address and leaves it to the second, which
/// changed nothing about it. Undoing the second then keeps the entry the
/// attached address answers through; once the address is removed, undo
/// again takes the entry off.
#[tokio::test]
async fn undoing_two_setups_on_one_worker_oldest_first_keeps_the_address_served() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("undoing_two_setups_on_one_worker").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-same-worker").await;
    let worker = seed_worker(db, "homelab", "10.100.0.33").await;
    let host = "myapp.example.com";
    let domain = seed_custom_domain(db, project_id, environment_id, host).await;
    let address_id = format!("custom:{}", domain.id);
    let mut bound: project_custom_domains::ActiveModel = domain.clone().into();
    bound.audience = Set(temps_entities::audience::PRIVATE.into());
    bound.private_via = Set(Some("tailscale_serve".into()));
    bound.private_node_id = Set(Some(worker.id));
    bound.update(db).await.expect("on the worker");
    let mut entry: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, &address_id, host).await.into();
    entry.node_id = Set(worker.id);
    let entry = entry.update(db).await.expect("entry");
    let made = || serve_made_on(worker.id, entry.id, &address_id, host);
    let mut first_serve = made();
    first_serve.at = Utc::now() - chrono::Duration::hours(1);
    let first = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[
            done_entry(
                Intent::CustomDomain {
                    domain: host.into(),
                    environment_id,
                },
                RunResource::CustomDomain {
                    id: domain.id,
                    domain: host.into(),
                },
            ),
            first_serve,
        ],
        None,
    )
    .await;
    let second = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Succeeded,
        &[made()],
        None,
    )
    .await;
    seed_serve_ref(db, entry.id, first.id).await;
    seed_serve_ref(db, entry.id, second.id).await;

    let attempt = service
        .undo(project_id, environment_id, first.id)
        .await
        .expect("undo the first");
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
    assert!(custom_domain_exists(db, domain.id).await, "the second's");

    undo_leaves_the_entry(db, &service, &second, entry.id, domain.id, worker.id).await;

    project_custom_domains::Entity::delete_by_id(domain.id)
        .exec(db)
        .await
        .expect("remove the address");
    service
        .undo(project_id, environment_id, second.id)
        .await
        .expect("undo the second");
    agent_removes(db, entry.id).await;
}

/// An address moved to another project stays bound to its worker. Undoing
/// the setup that made it leaves both the address and the Serve entry it
/// answers through, says so, and finishes.
#[tokio::test]
async fn undo_leaves_an_address_moved_to_another_project_served() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("undo_leaves_a_moved_address").await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-moved-from").await;
    let (other_project, other_environment) = seed_environment(db, "undo-moved-to").await;
    let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
    let mut moved: project_custom_domains::ActiveModel =
        project_custom_domains::Entity::find_by_id(seeded.domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("address")
            .into();
    moved.project_id = Set(other_project);
    moved.environment_id = Set(other_environment);
    moved.update(db).await.expect("moved");

    let attempt = service
        .undo(project_id, environment_id, seeded.run.id)
        .await
        .expect("undo");
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
    assert_eq!(
        serve_entry_state(db, seeded.entry.id).await.as_deref(),
        Some(tailnet_serve_entries::STATE_ACTIVE)
    );
    let now = project_custom_domains::Entity::find_by_id(seeded.domain.id)
        .one(db)
        .await
        .expect("read")
        .expect("address");
    assert_eq!(now.private_node_id, Some(seeded.b.id));
}

/// An address moved to another project keeps its certificate: undoing
/// the setup that ordered it deletes neither, while the same undo of an
/// address still its own deletes both and leaves the neighbour's alone.
#[tokio::test]
async fn undo_keeps_the_certificate_of_an_address_moved_to_another_project() {
    use sea_orm::ActiveModelTrait;
    let Some((test_db, service)) =
        reachability_service("undo_keeps_a_moved_address_certificate").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "cert-moved-from").await;
    let (other_project, other_environment) = seed_environment(db, "cert-moved-to").await;
    let mut seeded = Vec::new();
    for host in ["moved.example.com", "own.example.com"] {
        let address = seed_custom_domain(db, project_id, environment_id, host).await;
        let row = domain_row(host).insert(db).await.expect("row").id;
        let entry = |intent: Intent, resource: RunResource| JournalEntry {
            state: JournalState::Done,
            resource: Some(resource),
            ..JournalEntry::pending(intent.key(0), intent, Utc::now())
        };
        let journal = [
            entry(
                Intent::CustomDomain {
                    domain: host.into(),
                    environment_id,
                },
                RunResource::CustomDomain {
                    id: address.id,
                    domain: host.into(),
                },
            ),
            entry(
                Intent::Certificate {
                    domain: host.into(),
                },
                RunResource::Certificate {
                    domain: host.into(),
                    domain_id: Some(row),
                },
            ),
        ];
        let run = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &journal,
            None,
        )
        .await;
        seeded.push((address.id, row, run.id));
    }
    let [(moved, moved_row, moved_run), (own, own_row, own_run)] = seeded[..] else {
        unreachable!()
    };
    move_to_project(db, moved, other_project, other_environment).await;

    for run in [moved_run, own_run] {
        let attempt = service
            .undo(project_id, environment_id, run)
            .await
            .expect("undo");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
    }
    assert!(custom_domain_exists(db, moved).await);
    assert!(row_exists(db, moved_row).await);
    assert!(!custom_domain_exists(db, own).await);
    assert!(!row_exists(db, own_row).await);
}

/// Undoing a setup that ordered a certificate keeps it once another address
/// took over the name, however it did, and whether the setup attached the
/// address or found it attached. The address the setup worked on, still
/// there, loses it.
#[tokio::test]
async fn undo_keeps_the_certificate_whatever_took_the_name_over() {
    use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};
    let Some((test_db, service)) =
        reachability_service("undo_keeps_the_certificate_whatever_took_the_name_over").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "cert-replaced").await;
    let (_, other_environment) = seed_environment(db, "cert-taken-by").await;
    let then = Utc::now() - chrono::Duration::hours(2);
    let before = then - chrono::Duration::hours(1);

    #[derive(Debug, Clone, Copy)]
    enum Since {
        Nothing,
        /// Removed and attached again to the same environment.
        Reattached,
        /// Removed, and an older address renamed to it.
        Renamed,
        /// Removed, and added to another project's environment.
        EnvironmentDomain,
        CustomRoute,
        TraefikRoute,
        /// Suppressed: it answers nothing.
        DisabledRoute,
        /// Another environment's own address, never stored.
        PreviewLabel,
        /// This environment's own address, never stored.
        OwnPreviewLabel,
        /// A wildcard from before the setup, which serves the name now.
        WildcardDomain,
        WildcardRoute,
        /// The same wildcard, the address still there.
        WildcardBefore,
        /// Every case before it runs without the optional functions table.
        Function,
    }
    // (what happened since, did the run attach it, did it record the address
    // it found, is the certificate kept)
    for (n, (since, attached_it, recorded, kept)) in [
        (Since::Nothing, true, false, false),
        (Since::Nothing, false, true, false),
        (Since::Nothing, false, false, false),
        (Since::Reattached, true, false, true),
        (Since::Reattached, false, true, true),
        (Since::Reattached, false, false, true),
        (Since::Renamed, false, true, true),
        (Since::EnvironmentDomain, true, false, true),
        (Since::EnvironmentDomain, false, false, true),
        (Since::CustomRoute, true, false, true),
        (Since::TraefikRoute, true, false, true),
        (Since::DisabledRoute, true, false, false),
        (Since::PreviewLabel, true, false, true),
        (Since::PreviewLabel, false, false, true),
        (Since::OwnPreviewLabel, true, false, true),
        (Since::OwnPreviewLabel, false, true, true),
        (Since::WildcardDomain, true, false, true),
        (Since::WildcardRoute, false, true, true),
        (Since::WildcardBefore, false, true, false),
        (Since::WildcardBefore, true, false, false),
        (Since::Function, true, false, true),
        (Since::Nothing, true, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let case = format!("{since:?}, attached {attached_it}, recorded {recorded}");
        let parent = format!("case{n}.example.com");
        let host = format!("app.{parent}");
        let address_at = |at| {
            let host = host.clone();
            async move {
                let mut row: project_custom_domains::ActiveModel =
                    seed_custom_domain(db, project_id, environment_id, &host)
                        .await
                        .into();
                row.created_at = Set(at);
                row.update(db).await.expect("address").id
            }
        };
        let address = address_at(before).await;
        let row = domain_row(&host).insert(db).await.expect("row").id;
        let entry = |intent: Intent, resource: RunResource| JournalEntry {
            state: JournalState::Done,
            resource: Some(resource),
            ..JournalEntry::pending(intent.key(0), intent, then)
        };
        let mut journal = Vec::new();
        if attached_it {
            journal.push(entry(
                Intent::CustomDomain {
                    domain: host.clone(),
                    environment_id,
                },
                RunResource::CustomDomain {
                    id: address,
                    domain: host.clone(),
                },
            ));
        }
        journal.push(entry(
            Intent::Certificate {
                domain: host.clone(),
            },
            RunResource::Certificate {
                domain: host.clone(),
                domain_id: Some(row),
            },
        ));
        let mut run: reachability_runs::ActiveModel = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &journal,
            None,
        )
        .await
        .into();
        run.address = Set(Some(host.clone()));
        if recorded {
            run.context = Set(serde_json::json!({ "existing_address_id": address }));
        }
        let run = run.update(db).await.expect("run");

        if !matches!(since, Since::Nothing | Since::WildcardBefore) {
            project_custom_domains::Entity::delete_by_id(address)
                .exec(db)
                .await
                .expect("removed");
        }
        let now = Utc::now();
        match since {
            Since::Nothing => {}
            Since::Reattached => {
                address_at(now).await;
            }
            Since::Renamed => {
                address_at(before).await;
            }
            Since::EnvironmentDomain => {
                environment_domains::ActiveModel {
                    environment_id: Set(other_environment),
                    domain: Set(host.clone()),
                    created_at: Set(now),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("environment domain");
            }
            Since::CustomRoute | Since::DisabledRoute | Since::WildcardRoute => {
                let (domain, at) = match since {
                    Since::WildcardRoute => (format!("*.{parent}"), before),
                    _ => (host.clone(), now),
                };
                custom_routes::ActiveModel {
                    domain: Set(domain),
                    host: Set("10.0.0.9".into()),
                    port: Set(8080),
                    enabled: Set(!matches!(since, Since::DisabledRoute)),
                    created_at: Set(at),
                    updated_at: Set(at),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("custom route");
            }
            Since::PreviewLabel | Since::OwnPreviewLabel => {
                let mut settings = service.deps.config.get_settings().await.expect("settings");
                settings.preview_domain = parent.clone();
                service
                    .deps
                    .config
                    .update_settings(settings)
                    .await
                    .expect("save settings");
                let id = match since {
                    Since::OwnPreviewLabel => environment_id,
                    _ => other_environment,
                };
                environments::ActiveModel {
                    id: Set(id),
                    subdomain: Set("app".into()),
                    ..Default::default()
                }
                .update(db)
                .await
                .expect("environment");
            }
            Since::WildcardDomain | Since::WildcardBefore => {
                let mut row: project_custom_domains::ActiveModel =
                    seed_custom_domain(db, project_id, environment_id, &format!("*.{parent}"))
                        .await
                        .into();
                row.created_at = Set(before);
                row.updated_at = Set(before);
                row.update(db).await.expect("wildcard");
            }
            Since::TraefikRoute => {
                traefik_discovered_routes::ActiveModel {
                    host: Set(host.clone()),
                    router_name: Set("app".into()),
                    target_container_id: Set("abc123".into()),
                    target_container_name: Set("whoami".into()),
                    target_port: Set(80),
                    network: Set("temps".into()),
                    tls: Set(true),
                    enabled: Set(true),
                    last_seen_at: Set(now),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(db)
                .await
                .expect("discovered route");
            }
            Since::Function => {
                db.execute_unprepared(&format!(
                    "CREATE TABLE functions (id BIGSERIAL PRIMARY KEY, hostname TEXT NOT NULL);
                     INSERT INTO functions (hostname) VALUES ('{host}');"
                ))
                .await
                .expect("function");
            }
        }

        let attempt = service
            .undo(project_id, environment_id, run.id)
            .await
            .expect("undo");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{case}: {:?}",
            attempt.run.error
        );
        assert_eq!(
            row_exists(db, row).await,
            kept,
            "{case}: {:?}",
            attempt.results
        );
    }
}

/// The sign-in an address asks for is its own: undoing the setup of an
/// address removed since leaves the one attached again under the name behind
/// its sign-in, even when told to put the earlier audience back. The setup's
/// own address, still there, is public again.
#[tokio::test]
async fn undo_never_opens_an_address_attached_again() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("undo_never_opens_an_address").await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "still-gated").await;
    let signed_in = AddressAudience::signed_in(GateKind::Temps, None);
    for (host, replaced) in [("again.example.com", true), ("same.example.com", false)] {
        let gated = || async {
            let row = seed_custom_domain(db, project_id, environment_id, host).await;
            let mut active: project_custom_domains::ActiveModel = row.into();
            set_address_audience_on(&mut active, &AddressAudience::public(), &signed_in);
            active.update(db).await.expect("gated")
        };
        let mut address = gated().await;
        let intent = Intent::AddressAudience {
            hostname: host.into(),
            before: AddressAudience::public(),
            after: signed_in.clone(),
        };
        let entry = JournalEntry {
            state: JournalState::Done,
            resource: Some(RunResource::AddressAudience {
                hostname: host.into(),
                before: AddressAudience::public(),
                after: signed_in.clone(),
            }),
            undo_decision: Some(Decision::Overwrite),
            ..JournalEntry::pending(intent.key(0), intent, Utc::now())
        };
        let mut run: reachability_runs::ActiveModel = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[entry],
            None,
        )
        .await
        .into();
        run.address = Set(Some(host.into()));
        run.context = Set(serde_json::json!({ "existing_address_id": address.id }));
        let run = run.update(db).await.expect("run");
        if replaced {
            project_custom_domains::Entity::delete_by_id(address.id)
                .exec(db)
                .await
                .expect("removed");
            address = gated().await;
        }

        let attempt = service
            .undo(project_id, environment_id, run.id)
            .await
            .expect("undo");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{host}: {:?}",
            attempt.run.error
        );
        let now = project_custom_domains::Entity::find_by_id(address.id)
            .one(db)
            .await
            .expect("read")
            .expect("the address");
        let expected = if replaced { "signed_in" } else { "public" };
        assert_eq!(now.audience, expected, "{host}: {:?}", attempt.results);
    }
}

/// Waits until a statement on `table` waits for a lock another transaction
/// holds.
async fn wait_until_blocked_on(db: &DatabaseConnection, table: &str) {
    use sea_orm::{ConnectionTrait, Statement};
    for _ in 0..200 {
        let waiting: i32 = db
            .query_one(Statement::from_sql_and_values(
                db.get_database_backend(),
                "SELECT count(*)::int4 AS n FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND query ILIKE '%' || $1 || '%'",
                [table.into()],
            ))
            .await
            .expect("activity")
            .and_then(|row| row.try_get("", "n").ok())
            .unwrap_or(0);
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("undo never waited for the address to finish moving");
}

/// An address removed after the setup that found it started is not attached
/// again by that setup, nor is one it never found refused.
#[tokio::test]
async fn an_address_removed_during_its_setup_is_not_attached_again() {
    let Some((test_db, service)) = reachability_service("address_removed_during_setup").await
    else {
        return;
    };
    let db = test_db.db.clone();
    let (project_id, environment_id) = seed_environment(&db, "removed").await;
    let host = "removed.example.com";
    let row = seed_custom_domain(&db, project_id, environment_id, host).await;
    let mut ops = service.ops(Some(project_id), Some(environment_id));
    ops.existing_address = Some((host.to_string(), row.id));
    project_custom_domains::Entity::delete_by_id(row.id)
        .exec(db.as_ref())
        .await
        .expect("removed");

    let error = ops
        .attach_domain(project_id, environment_id, host, None)
        .await
        .expect_err("removed since");
    assert!(error.contains("removed since"), "{error}");
    assert_eq!(ops.find_custom_domain(host).await, Ok(None));
    ops.attach_domain(project_id, environment_id, "new.example.com", None)
        .await
        .expect("never found, so attached");
}

/// The address moves to another project while undo is putting back who it is
/// for or what it answers: undo waits for the move, sees it, and leaves the
/// address as it is there. A choice made after undo read the address stays
/// too.
#[tokio::test]
async fn undo_never_changes_an_address_moving_away() {
    use sea_orm::{ActiveModelTrait, Set, TransactionTrait};
    let Some((test_db, service)) = reachability_service("undo_choices_racing_a_move").await else {
        return;
    };
    let db = test_db.db.clone();
    let (project_id, environment_id) = seed_environment(&db, "gated-from").await;
    let (other_project, other_environment) = seed_environment(&db, "gated-to").await;
    let signed_in = AddressAudience::signed_in(GateKind::Temps, None);
    for (host, audience) in [("gate.example.com", true), ("http.example.com", false)] {
        let row = seed_custom_domain(&db, project_id, environment_id, host).await;
        let mut active: project_custom_domains::ActiveModel = row.into();
        set_address_audience_on(&mut active, &AddressAudience::public(), &signed_in);
        active.http_policy = Set(Some(HttpPolicy::HttpsOnly.as_str().into()));
        let before = active.update(db.as_ref()).await.expect("gated");
        // The run knows the address by its name only: its id would still match
        // once it moved.
        let ops = service.ops(Some(project_id), Some(environment_id));
        let put_back = {
            let signed_in = signed_in.clone();
            async move |held: bool| {
                if audience {
                    let held = held.then_some(&signed_in);
                    ops.set_address_audience(host, &AddressAudience::public(), held)
                        .await
                } else {
                    let held = held.then_some(Some(HttpPolicy::HttpsOnly));
                    ops.set_http_policy(host, None, held).await
                }
            }
        };

        let moving = db.begin().await.expect("transaction");
        project_custom_domains::ActiveModel {
            id: Set(before.id),
            project_id: Set(other_project),
            environment_id: Set(other_environment),
            ..Default::default()
        }
        .update(&moving)
        .await
        .expect("moved");
        let (undone, ()) = tokio::join!(put_back(false), async {
            wait_until_blocked_on(&db, "project_custom_domains").await;
            moving.commit().await.expect("commit");
        });
        let error = undone.expect_err("the address is another project's");
        assert!(error.contains("not attached"), "{error}");
        let now = project_custom_domains::Entity::find_by_id(before.id)
            .one(db.as_ref())
            .await
            .expect("read")
            .expect("the address");
        assert_eq!(now.project_id, other_project);
        assert_eq!(now.audience, "signed_in", "{host}");
        assert_eq!(now.http_policy, before.http_policy, "{host}");

        // Back on this run's environment, with another choice made since.
        let mut active: project_custom_domains::ActiveModel = now.into();
        active.project_id = Set(project_id);
        active.environment_id = Set(environment_id);
        active.gate_allow = Set(Some(serde_json::json!({ "users": [7] })));
        active.http_policy = Set(Some(HttpPolicy::AllowHttp.as_str().into()));
        let chosen = active.update(db.as_ref()).await.expect("chosen again");
        let error = put_back(true).await.expect_err("chosen again since");
        assert!(error.contains("just changed"), "{error}");
        let now = project_custom_domains::Entity::find_by_id(before.id)
            .one(db.as_ref())
            .await
            .expect("read")
            .expect("the address");
        assert_eq!(now, chosen, "{host}");
        // What was read last is what is there: put back.
        put_back(false).await.expect("put back");
    }
}

/// The address moves to another project while undo is removing its
/// certificate: undo waits for the move, sees it, and keeps the certificate.
#[tokio::test]
async fn undo_never_deletes_the_certificate_of_an_address_moving_away() {
    use sea_orm::{ActiveModelTrait, Set, TransactionTrait};
    let Some((test_db, service)) = reachability_service("undo_racing_a_move").await else {
        return;
    };
    let db = test_db.db.clone();
    let host = "moving.example.com";
    let (project_id, environment_id) = seed_environment(&db, "moves-from").await;
    let (other_project, other_environment) = seed_environment(&db, "moves-to").await;
    let address = seed_custom_domain(&db, project_id, environment_id, host).await;
    let row = domain_row(host).insert(db.as_ref()).await.expect("row").id;
    let mut ops = service.ops(Some(project_id), Some(environment_id));
    ops.existing_address = Some((host.to_string(), address.id));
    let of_run = RunAddress {
        id: None,
        changed_at: Utc::now(),
        detached: false,
    };

    let moving = db.begin().await.expect("transaction");
    project_custom_domains::ActiveModel {
        id: Set(address.id),
        project_id: Set(other_project),
        environment_id: Set(other_environment),
        ..Default::default()
    }
    .update(&moving)
    .await
    .expect("moved");
    assert_eq!(
        ops.address_not_ours(host, &of_run).await,
        Ok(None),
        "nobody sees the move yet"
    );
    let undo = tokio::spawn(async move { ops.delete_certificate(host, Some(row), &of_run).await });
    wait_until_blocked_on(&db, "project_custom_domains").await;
    moving.commit().await.expect("commit");

    assert_eq!(
        undo.await.expect("undo"),
        Ok(CertificateUndo::Kept(NotOurs::Moved.why().into()))
    );
    assert!(row_exists(&db, row).await);
}

/// A run that stopped before recording what it made finds it again only when
/// the row says that run made it: one of the same name, made by another run
/// or a person, is theirs, and undo never removes it.
#[tokio::test]
async fn a_run_finds_again_only_what_it_made() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("a_run_finds_its_own").await else {
        return;
    };
    let db = test_db.db.as_ref();
    let now = Utc::now();
    let account =
        |name: &str, description: Option<String>| temps_entities::dns_providers::ActiveModel {
            name: Set(name.into()),
            provider_type: Set("cloudflare".into()),
            credentials: Set("sealed".into()),
            is_active: Set(true),
            description: Set(description),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
    let connector = |name: &str, provider: &str, settings: Value| ingress_connectors::ActiveModel {
        name: Set(name.into()),
        provider: Set(provider.into()),
        dns_provider_id: Set(None),
        domain: Set("example.com".into()),
        settings: Set(settings),
        edge_port: Set(8443),
        auto_publish: Set(true),
        status: Set("ready".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    let own = account("Mine", Some(added_by_run(5)))
        .insert(db)
        .await
        .expect("provider");
    let theirs = account("Theirs", Some("Added by Make it reachable".into()))
        .insert(db)
        .await
        .expect("provider");
    let marked = serde_json::json!({ "created_by_run": 5 });
    connector("mine", "cloudflare_tunnel", marked.clone())
        .insert(db)
        .await
        .expect("tunnel");
    connector("theirs", "cloudflare_tunnel", serde_json::json!({}))
        .insert(db)
        .await
        .expect("tunnel");
    connector("client", crate::providers::tailscale::KIND, marked)
        .insert(db)
        .await
        .expect("client");
    for provider in [own.id, theirs.id] {
        temps_entities::dns_managed_domains::ActiveModel {
            provider_id: Set(provider),
            domain: Set(format!("zone{provider}.example.com")),
            auto_manage: Set(true),
            proxied_by_default: Set(false),
            verified: Set(true),
            generated_hostname_mode: Set("standard".into()),
            sync_generated_records: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("zone");
    }

    let ops = service.ops(None, None);
    let provider = |name: &str| Intent::DnsProvider { name: name.into() };
    let tunnel = |name: &str| Intent::Connector { name: name.into() };
    let zone = |id: i32| Intent::ManagedDomain {
        provider_id: id,
        domain: format!("zone{id}.example.com"),
    };
    for (run, intent, found) in [
        (5, provider("Mine"), true),
        (6, provider("Mine"), false),
        (5, provider("Theirs"), false),
        (5, tunnel("mine"), true),
        (6, tunnel("mine"), false),
        (5, tunnel("theirs"), false),
        (5, zone(own.id), true),
        (6, zone(own.id), false),
        (5, zone(theirs.id), false),
    ] {
        let answer = ops.find(run, &intent).await.expect("find");
        assert_eq!(answer.is_some(), found, "run {run}: {intent:?}");
    }
    use crate::providers::tailscale::run::TailscaleOps;
    for (run, found) in [(5, true), (6, false)] {
        let answer = ops.find_credential(run, "client").await.expect("find");
        assert_eq!(answer.is_some(), found, "run {run}");
    }
}

/// Lets everything through, once the run was changed.
struct ChangesTheRun {
    db: Arc<DatabaseConnection>,
    run_id: i32,
}

#[async_trait]
impl temps_core::SensitiveActionAuthorizer for ChangesTheRun {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        use sea_orm::{ActiveModelTrait, Set};
        reachability_runs::ActiveModel {
            id: Set(self.run_id),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .update(self.db.as_ref())
        .await
        .expect("changed");
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

struct NoAudit;

#[async_trait]
impl temps_core::AuditLogger for NoAudit {
    async fn create_audit_log(
        &self,
        _operation: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

/// What a request is allowed to undo is what it read: when the run changes
/// after that, undoing it and answering its conflict are both refused, and
/// nothing is removed.
#[tokio::test]
async fn a_run_changed_after_it_was_authorized_is_not_undone() {
    use super::super::handlers::{
        decide_reachability_conflict, undo_reachability_run, ReachabilityAppState,
    };
    use axum::{
        extract::{Path, State},
        Extension, Json,
    };
    use sea_orm::ActiveModelTrait;
    let Some((test_db, service)) = reachability_service("a_run_changed_after").await else {
        return;
    };
    let db = test_db.db.clone();
    let (project_id, environment_id) = seed_environment(&db, "authorized-once").await;
    let host = "app.example.com";
    let row = domain_row(host).insert(db.as_ref()).await.expect("row").id;
    let certificate = done_entry(
        Intent::Certificate {
            domain: host.into(),
        },
        RunResource::Certificate {
            domain: host.into(),
            domain_id: Some(row),
        },
    );
    let changed = Intent::DnsRecord {
        hostname: host.into(),
        label: "app".into(),
        record_type: "A".into(),
    };
    let conflict = JournalEntry {
        state: JournalState::Conflict,
        conflict: Some("203.0.113.9".into()),
        ..JournalEntry::pending(changed.key(0), changed.clone(), Utc::now())
    };
    let service = Arc::new(service);
    let now = Utc::now();
    let user = temps_entities::users::Model {
        id: 1,
        name: "Admin".into(),
        email: "admin@example.com".into(),
        password_hash: None,
        email_verified: true,
        email_verification_token: None,
        email_verification_expires: None,
        password_reset_token: None,
        password_reset_expires: None,
        must_change_password: false,
        deleted_at: None,
        mfa_secret: None,
        mfa_enabled: false,
        mfa_recovery_codes: None,
        oidc_subject: None,
        oidc_provider_id: None,
        created_at: now,
        updated_at: now,
    };
    let metadata = || {
        Extension(temps_core::RequestMetadata {
            ip_address: "127.0.0.1".into(),
            user_agent: "test".into(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        })
    };
    for decide in [false, true] {
        let (run_state, journal) = if decide {
            (
                RunState::UndoPaused,
                vec![certificate.clone(), conflict.clone()],
            )
        } else {
            (RunState::Succeeded, vec![certificate.clone()])
        };
        let run = seed_run_in(&db, project_id, environment_id, run_state, &journal, None).await;
        let state = State(Arc::new(ReachabilityAppState {
            service: service.clone(),
            audit_service: Arc::new(NoAudit),
            project_access_checker: None,
            sensitive_action_authorizer: Arc::new(ChangesTheRun {
                db: db.clone(),
                run_id: run.id,
            }),
        }));
        let auth = temps_auth::RequireAuth(temps_auth::AuthContext::new_persisted_session(
            user.clone(),
            temps_auth::permissions::Role::Admin,
            1,
        ));
        let path = Path((project_id, environment_id, run.id));
        let answered = if decide {
            let request = DecideRequest {
                key: conflict.key.clone(),
                decision: Decision::Keep,
            };
            decide_reachability_conflict(auth, state, metadata(), path, Json(request))
                .await
                .map(|_| ())
        } else {
            undo_reachability_run(auth, state, metadata(), path)
                .await
                .map(|_| ())
        };
        let refused = answered.expect_err("the run changed");
        assert_eq!(
            refused.status_code,
            axum::http::StatusCode::CONFLICT,
            "decide {decide}: {refused:?}"
        );
        assert!(row_exists(&db, row).await, "decide {decide}");
    }
}

/// Attach `domain_id` to another project, which keeps its worker.
async fn move_to_project(
    db: &sea_orm::DatabaseConnection,
    domain_id: i32,
    project_id: i32,
    environment_id: i32,
) {
    use sea_orm::{ActiveModelTrait, Set};
    project_custom_domains::ActiveModel {
        id: Set(domain_id),
        project_id: Set(project_id),
        environment_id: Set(environment_id),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("moved");
}

/// The entry undo left to an address that moved to another project goes
/// once that project removes the address, though its own setup never made
/// the entry; until then, and while anything else needs one, every entry
/// stays.
#[tokio::test]
async fn an_entry_left_to_a_moved_address_goes_once_the_address_does() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("an_entry_left_to_a_moved").await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "left-from").await;
    let (other_project, other_environment) = seed_environment(db, "left-to").await;
    let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
    move_to_project(db, seeded.domain.id, other_project, other_environment).await;
    let attempt = service
        .undo(project_id, environment_id, seeded.run.id)
        .await
        .expect("undo");
    assert_eq!(attempt.run.state, RunState::Undone);

    // Another address's entry, whose setup stands though the address is
    // not bound to the worker (yet), and one of an environment's own.
    let neighbour = seed_serve_entry(db, "custom:900001", "other.example.com").await;
    let standing = seed_run_in(
        db,
        other_project,
        other_environment,
        RunState::Succeeded,
        &[],
        None,
    )
    .await;
    seed_serve_ref(db, neighbour.id, standing.id).await;
    let environments = seed_serve_entry(db, "environment:900001", "env.example.com").await;
    let stay = || async {
        for id in [neighbour.id, environments.id] {
            assert_eq!(
                serve_entry_state(db, id).await.as_deref(),
                Some(tailnet_serve_entries::STATE_ACTIVE),
                "an entry something needs went"
            );
        }
    };

    service.reconcile().await;
    assert_eq!(
        serve_entry_state(db, seeded.entry.id).await.as_deref(),
        Some(tailnet_serve_entries::STATE_ACTIVE),
        "the moved address still answers through it"
    );
    stay().await;

    project_custom_domains::Entity::delete_by_id(seeded.domain.id)
        .exec(db)
        .await
        .expect("the other project removes it");
    service.reconcile().await;
    // On its way out: its agent takes it off the worker.
    agent_removes(db, seeded.entry.id).await;
    stay().await;

    // One whose setups are gone with their project counts as unused too.
    let orphan = seed_serve_entry(db, "custom:900002", "gone.example.com").await;
    let mut conflicted: tailnet_serve_entries::ActiveModel =
        seed_serve_entry(db, "custom:900003", "taken.example.com")
            .await
            .into();
    conflicted.report = Set(Some(tailnet_serve_entries::REPORT_CONFLICT.into()));
    let conflicted = conflicted.update(db).await.expect("conflict");
    service.reconcile().await;
    agent_removes(db, orphan.id).await;
    assert_eq!(
        serve_entry_state(db, conflicted.id).await,
        None,
        "its agent wrote nothing, so there is nothing to wait for"
    );
    stay().await;
}

/// Renaming an address leaves the entry serving a name nobody has, so
/// undo takes it off instead of keeping it for the address.
#[tokio::test]
async fn undo_takes_off_the_entry_of_an_address_renamed_since() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("undo_takes_off_a_renamed").await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-renamed").await;
    let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
    let named = |name: &str| project_custom_domains::ActiveModel {
        id: Set(seeded.domain.id),
        domain: Set(name.into()),
        ..Default::default()
    };
    let still_there = || async {
        super::super::serve_entries::address_on(
            db,
            seeded.b.id,
            &seeded.address_id,
            "myapp.example.com",
        )
        .await
        .expect("read")
    };
    // The same name written otherwise is not a rename.
    named("MyApp.example.com.").update(db).await.expect("case");
    assert!(still_there().await);
    named("shop.example.com").update(db).await.expect("renamed");
    assert!(!still_there().await);

    service
        .undo(project_id, environment_id, seeded.run.id)
        .await
        .expect("undo");
    agent_removes(db, seeded.entry.id).await;
}

/// An Access app counts as in use while an address of any project or
/// environment signs people in through it, and not for another app's.
#[tokio::test]
async fn an_access_app_is_in_use_while_any_address_signs_in_through_it() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) = reachability_service("an_access_app_is_in_use").await else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "access-in-use").await;
    let provider = |name: &str, account: &str| {
        let now = Utc::now();
        temps_entities::cloudflare_access_providers::ActiveModel {
            name: Set(name.into()),
            account_id: Set(account.into()),
            team_domain: Set("team.cloudflareaccess.com".into()),
            api_token_encrypted: Set("sealed".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
    };
    let one = provider("one", "a").insert(db).await.expect("provider");
    let two = provider("two", "b").insert(db).await.expect("provider");
    // Another token saved for the first one's account.
    let again = provider("again", "a").insert(db).await.expect("provider");
    let in_use = |provider_id: i32, app: &'static str| {
        let access = service.deps.access.clone();
        async move { access.app_in_use(provider_id, app).await.expect("read") }
    };
    assert!(!in_use(one.id, "app-1").await);

    let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
    let gate = |app: Option<&str>| project_custom_domains::ActiveModel {
        id: Set(domain.id),
        audience: Set(if app.is_some() { "signed_in" } else { "public" }.into()),
        gate: Set(app.map(|_| "cloudflare_access".to_string())),
        gate_access_provider_id: Set(app.map(|_| one.id)),
        gate_access_app_id: Set(app.map(str::to_string)),
        gate_access_aud: Set(app.map(|a| format!("aud-{a}"))),
        ..Default::default()
    };
    gate(Some("app-1")).update(db).await.expect("gated");
    assert!(in_use(one.id, "app-1").await);
    assert!(!in_use(one.id, "app-2").await);
    assert!(!in_use(two.id, "app-1").await);
    assert!(in_use(again.id, "app-1").await, "the same account's app");
    assert!(!in_use(again.id, "app-2").await);
    gate(None).update(db).await.expect("public again");
    assert!(!in_use(one.id, "app-1").await);
}

/// A removal that failed, then was found already settled by a retry
/// (which reports nothing for it), no longer shows as failed; one still
/// to retry does. Once the run is undone, no failure stands.
#[test]
fn a_failure_settled_by_a_retry_no_longer_shows() {
    let record = RunResource::DnsRecord {
        hostname: "myapp.example.com".into(),
        label: "myapp".into(),
        record_type: "A".into(),
        content: None,
    };
    let other = RunResource::DnsProvider {
        id: 3,
        name: "Cloudflare".into(),
    };
    let entry = |resource: &RunResource, state: JournalState| JournalEntry {
        state,
        resource: Some(resource.clone()),
        ..JournalEntry::pending(
            format!("{resource:?}"),
            Intent::DnsProvider {
                name: "Cloudflare".into(),
            },
            Utc::now(),
        )
    };
    let failed = vec![
        UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
        UndoResult::failed(other.clone(), "Removed the provider", "still in use"),
    ];
    let journal = [
        entry(&record, JournalState::Absent),
        entry(&other, JournalState::Done),
    ];
    let mut all = failed.clone();
    forget_settled_failures(&mut all, &journal, false);
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].resource, other);

    let mut all = failed;
    forget_settled_failures(&mut all, &journal, true);
    assert!(all.is_empty(), "{all:?}");
}

/// The run shows where each resource stands now: a removal that failed
/// and later succeeded shows as removed, not as both.
#[test]
fn a_later_success_replaces_an_earlier_failure() {
    let record = RunResource::DnsRecord {
        hostname: "myapp.example.com".into(),
        label: "myapp".into(),
        record_type: "A".into(),
        content: None,
    };
    let other = RunResource::DnsProvider {
        id: 3,
        name: "Cloudflare".into(),
    };
    let mut all = vec![
        UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
        UndoResult::failed(other.clone(), "Removed the provider", "still in use"),
    ];
    merge_undo_results(
        &mut all,
        [UndoResult::done(record.clone(), "Removed the record")],
    );
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(all.iter().any(|r| r.resource == other && !r.ok));
    assert!(all.iter().any(|r| r.resource == record && r.ok));

    // A row saved before this shows the same.
    let mut row = run_row(serde_json::json!([]), serde_json::json!([]));
    row.undo = Some(
        serde_json::to_value(vec![
            UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
            UndoResult::done(record.clone(), "Removed the record"),
        ])
        .expect("undo"),
    );
    let shown = run_view(&row).undo;
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].ok);
}

/// The Serve entry a paused undo waits on, as recorded before it stopped.
fn serve_being_removed(entry_id: i32) -> JournalEntry {
    let intent = Intent::TailscaleServe {
        node_id: 9_999,
        node_name: "homelab".into(),
        address_id: "custom:50".into(),
        hostname: "homelab.example.ts.net".into(),
        service: None,
    };
    JournalEntry {
        deleting: true,
        resource: Some(RunResource::TailscaleServe {
            node_id: 9_999,
            node_name: "homelab".into(),
            address_id: "custom:50".into(),
            hostname: "homelab.example.ts.net".into(),
            entry_id,
            created: true,
        }),
        ..JournalEntry::pending(intent.key(0), intent, Utc::now())
    }
}

/// Recovery of an undo parked on a Serve removal carries on as an undo:
/// once the entry is gone the run is left to undo again, never to
/// resume; when the worker went away, the run asks about the Serve entry
/// while undoing, and keeping it is accepted.
#[tokio::test]
async fn recovering_a_paused_undo_carries_it_on_as_an_undo() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, service)) =
        reachability_service("recovering_a_paused_undo_carries_it_on_as_an_undo").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let (project_id, environment_id) = seed_environment(db, "undo-recovery").await;

    // The agent took it off: the row is gone. The attempt before had
    // reported a failure, which is settled now.
    let removed = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Recovering,
        &[serve_being_removed(70)],
        Some(vec![
            undo_result(false, None),
            UndoResult::done(
                RunResource::DnsProvider {
                    id: 3,
                    name: "Cloudflare".into(),
                },
                "Removed the provider",
            ),
        ]),
    )
    .await;
    service.recover(removed.clone()).await;
    let after = service
        .find_run(project_id, environment_id, removed.id)
        .await
        .expect("run");
    // It was the last of it: undone, no longer live.
    assert_eq!(after.state, RunState::Undone.as_str(), "{:?}", after.error);
    assert_eq!(after.error, None);
    assert_eq!(after.live_url, None);
    let results = run_view(&after).undo;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].ok, "nothing failed of an undone run");

    // Something older is still to undo: left to undo again, never to
    // resume.
    let older = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Recovering,
        &[
            attached(999_999, "older.example.com"),
            serve_being_removed(71),
        ],
        Some(Vec::new()),
    )
    .await;
    service.recover(older.clone()).await;
    let after = service
        .find_run(project_id, environment_id, older.id)
        .await
        .expect("run");
    assert_eq!(after.state, RunState::Failed.as_str(), "{:?}", after.error);
    assert!(after
        .error
        .as_deref()
        .is_some_and(|e| e.contains("Undo again")));
    assert!(matches!(
        service
            .resume(
                project_id,
                environment_id,
                older.id,
                ResumeRequest::default()
            )
            .await,
        Err(ReachabilityError::Conflict(_))
    ));

    // The worker left the cluster while removing it: a conflict to
    // decide while undoing.
    let now = Utc::now();
    let entry = tailnet_serve_entries::ActiveModel {
        node_id: Set(9_999),
        node_name: Set("homelab".into()),
        address_id: Set("custom:50".into()),
        hostname: Set("homelab.example.ts.net".into()),
        private_via: Set("tailscale_serve".into()),
        state: Set(tailnet_serve_entries::STATE_REMOVING.into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("serve entry");
    let stuck = seed_run_in(
        db,
        project_id,
        environment_id,
        RunState::Recovering,
        &[serve_being_removed(entry.id)],
        Some(vec![undo_result(false, None)]),
    )
    .await;
    service.recover(stuck.clone()).await;
    let paused = service
        .find_run(project_id, environment_id, stuck.id)
        .await
        .expect("run");
    let results = run_view(&paused).undo;
    assert!(
        results.iter().any(|r| !r.ok),
        "a failure still stands while undo waits on a decision: {results:?}"
    );
    assert_eq!(
        paused.state,
        RunState::UndoPaused.as_str(),
        "{:?}",
        paused.error
    );
    assert!(
        paused.error.as_deref().is_some_and(|e| e.contains("Serve")),
        "{:?}",
        paused.error
    );
    let key = record_of(&paused).conflicts()[0].key.clone();
    let decided = service
        .decide(
            project_id,
            environment_id,
            stuck.id,
            DecideRequest {
                key,
                decision: Decision::Keep,
            },
        )
        .await
        .expect("keeping it is accepted while undoing");
    assert_eq!(
        decided.run.state,
        RunState::Undone,
        "{:?}",
        decided.run.error
    );
}

fn done_entry(intent: Intent, resource: RunResource) -> JournalEntry {
    JournalEntry {
        state: JournalState::Done,
        resource: Some(resource),
        ..JournalEntry::pending(intent.key(0), intent, Utc::now())
    }
}

/// A DNS record someone else changed after the run wrote it, waiting
/// for the user while undoing.
fn record_in_conflict() -> JournalEntry {
    let intent = Intent::DnsRecord {
        hostname: "myapp.example.com".into(),
        label: "myapp".into(),
        record_type: "A".into(),
    };
    JournalEntry {
        state: JournalState::Conflict,
        conflict: Some("A 198.51.100.7, which this run did not write".into()),
        resource: Some(RunResource::DnsRecord {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
            content: Some("203.0.113.5".into()),
        }),
        ..JournalEntry::pending(intent.key(0), intent, Utc::now())
    }
}

fn just_now(at: temps_core::DBDateTime) -> bool {
    Utc::now() - at < chrono::Duration::minutes(5)
}

/// An undone run shows when it was undone, not when it was set up.
#[tokio::test]
async fn an_undone_run_shows_when_it_was_undone() {
    let Some((test_db, service)) =
        reachability_service("an_undone_run_shows_when_it_was_undone").await
    else {
        return;
    };
    // A choice on an address that is no longer here: nothing to put back.
    let journal = [done_entry(
        Intent::HttpPolicy {
            hostname: "gone.example.com".into(),
            before: None,
            after: HttpPolicy::HttpsOnly,
        },
        RunResource::HttpPolicy {
            hostname: "gone.example.com".into(),
            before: None,
            after: HttpPolicy::HttpsOnly,
        },
    )];
    let row = seed_run(test_db.db.as_ref(), RunState::Succeeded, &journal).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );

    let attempt = service
        .undo(project_id, environment_id, row.id)
        .await
        .expect("undo");
    assert_eq!(
        attempt.run.state,
        RunState::Undone,
        "{:?}",
        attempt.run.error
    );
    let saved = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert!(
        just_now(saved.updated_at),
        "updated_at {}",
        saved.updated_at
    );
    assert!(
        saved.finished_at.is_some_and(just_now),
        "finished_at {:?}",
        saved.finished_at
    );
    assert_eq!(saved.live_url, None);
}

/// A decision while undoing that settles the last entry finishes the
/// undo: nothing is left for undo to carry on with, and the run is
/// undone, no longer live, rather than left failed for good.
#[tokio::test]
async fn a_decision_that_settles_the_last_entry_finishes_the_undo() {
    let Some((test_db, service)) =
        reachability_service("a_decision_that_settles_the_last_entry_finishes_the_undo").await
    else {
        return;
    };
    let conflict = record_in_conflict();
    let key = conflict.key.clone();
    let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );

    let decided = service
        .decide(
            project_id,
            environment_id,
            row.id,
            DecideRequest {
                key,
                decision: Decision::Keep,
            },
        )
        .await
        .expect("decide");
    assert_eq!(
        decided.run.state,
        RunState::Undone,
        "{:?}",
        decided.run.error
    );
    assert_eq!(decided.run.error, None);
    // Only what the decision itself kept: nothing was left to remove.
    let settled = decided.undo.expect("what the decision settled");
    assert_eq!(settled.len(), 1, "{settled:?}");
    assert!(settled[0].kept.is_some(), "{settled:?}");
    let saved = service
        .find_run(project_id, environment_id, row.id)
        .await
        .expect("run");
    assert_eq!(saved.state, RunState::Undone.as_str());
    assert_eq!(saved.live_url, None);
    assert!(
        just_now(saved.updated_at),
        "updated_at {}",
        saved.updated_at
    );
    assert!(
        saved.finished_at.is_some_and(just_now),
        "finished_at {:?}",
        saved.finished_at
    );
}

/// A decision that carries undo on returns what that undo did, so the
/// request can audit it like an undo.
#[tokio::test]
async fn a_decision_that_carries_undo_on_returns_what_it_did() {
    let Some((test_db, service)) =
        reachability_service("a_decision_that_carries_undo_on_returns_what_it_did").await
    else {
        return;
    };
    let provider = RunResource::DnsProvider {
        id: 999_999,
        name: "Cloudflare".into(),
    };
    let conflict = record_in_conflict();
    let key = conflict.key.clone();
    let journal = [
        done_entry(
            Intent::DnsProvider {
                name: "Cloudflare".into(),
            },
            provider.clone(),
        ),
        conflict,
    ];
    let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &journal).await;
    let (project_id, environment_id) = (
        row.project_id.expect("project"),
        row.environment_id.expect("environment"),
    );

    let decided = service
        .decide(
            project_id,
            environment_id,
            row.id,
            DecideRequest {
                key,
                decision: Decision::Keep,
            },
        )
        .await
        .expect("decide");
    let results = decided.undo.expect("the undo it carried on");
    // What the decision kept, then what the undo it carried on did.
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[0].kept.is_some(), "{results:?}");
    assert_eq!(results[1].resource, provider);
}

/// A resource undo kept on purpose settles the run like one it removed:
/// the run is undone and no longer live, and undo is not offered again.
/// Only a removal that failed leaves the run to retry.
#[test]
fn a_kept_resource_lets_the_run_be_undone() {
    let kept = UndoOutcome {
        results: vec![undo_result(true, Some("recorded before ids were kept"))],
        stopped: None,
    };
    assert_eq!(
        settle_undo(RunState::Succeeded, &kept),
        UndoSettlement {
            state: RunState::Undone,
            error: None,
            undone: true,
        }
    );

    let failed = UndoOutcome {
        results: vec![undo_result(false, None)],
        stopped: None,
    };
    let settled = settle_undo(RunState::Succeeded, &failed);
    assert_eq!(settled.state, RunState::Succeeded);
    assert!(!settled.undone);
    assert!(
        settled
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Undo again")),
        "{settled:?}"
    );
}

/// Why undo kept a certificate record, failing unless it kept it.
fn kept_reason(result: Result<CertificateUndo, String>) -> String {
    match result {
        Ok(CertificateUndo::Kept(reason)) => reason,
        other => panic!("expected the record to be kept, got {other:?}"),
    }
}

/// Undo deletes the row its run created, by id, with its certificate,
/// and nothing else: not a legacy row differing only in case, not a row
/// created later under the same name after the run's was deleted, and
/// not the run's row once an imported certificate replaced the one the
/// run ordered.
#[tokio::test]
async fn undo_deletes_only_the_row_its_run_created() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    let Some((test_db, domains_service)) = domains_test_service("reachability undo").await else {
        return;
    };
    let db = test_db.db.as_ref();

    // The run's row and a legacy spelling of the same host, each with a
    // certificate.
    let created = domain_row("app.example.test").insert(db).await.unwrap();
    acme_certificate(&created).insert(db).await.unwrap();
    let legacy = superseded_row("App.Example.TEST").insert(db).await.unwrap();
    acme_certificate(&legacy).insert(db).await.unwrap();

    undo_certificate(db, &domains_service, "App.Example.TEST", Some(created.id))
        .await
        .expect("undo deletes the run's row");
    assert!(!row_exists(db, created.id).await);
    assert!(row_exists(db, legacy.id).await);
    assert_eq!(certificate_names(db).await, vec!["App.Example.TEST"]);
    // Undone again, as a resumed undo would: nothing of the run's is left.
    undo_certificate(db, &domains_service, "App.Example.TEST", Some(created.id))
        .await
        .expect("an undo that already happened is done");
    assert!(row_exists(db, legacy.id).await);

    // A replacement created under the run's name after its row was
    // deleted is not the run's.
    let first = domain_row("shop.example.test").insert(db).await.unwrap();
    domains::Entity::delete_by_id(first.id)
        .exec(db)
        .await
        .unwrap();
    let replacement = domain_row("shop.example.test").insert(db).await.unwrap();
    acme_certificate(&replacement).insert(db).await.unwrap();
    undo_certificate(db, &domains_service, "shop.example.test", Some(first.id))
        .await
        .expect("the run's row is gone already");
    assert!(row_exists(db, replacement.id).await);
    assert!(certificate_names(db)
        .await
        .contains(&"shop.example.test".to_string()));

    // The run's row, its certificate since replaced by an import: kept,
    // and undo says why.
    let imported = domain_row("api.example.test").insert(db).await.unwrap();
    let mut active: domains::ActiveModel = imported.clone().into();
    active.verification_method = Set("manual".to_string());
    active.update(db).await.unwrap();
    let kept = kept_reason(
        undo_certificate(db, &domains_service, "api.example.test", Some(imported.id)).await,
    );
    assert!(kept.contains("imported"), "{kept}");
    assert!(row_exists(db, imported.id).await);

    // A journal written before ids were kept cannot prove which row its
    // run made: undo keeps it and says so.
    let old = domain_row("old.example.test").insert(db).await.unwrap();
    let kept = kept_reason(undo_certificate(db, &domains_service, "Old.Example.TEST", None).await);
    assert!(kept.contains("cannot tell"), "{kept}");
    assert!(row_exists(db, old.id).await);
}

/// [`delete_run_certificate`] in a transaction of its own.
async fn undo_certificate(
    db: &sea_orm::DatabaseConnection,
    domains: &DomainService,
    host: &str,
    domain_id: Option<i32>,
) -> Result<CertificateUndo, String> {
    use sea_orm::TransactionTrait;
    let txn = db.begin().await.expect("transaction");
    let undone = delete_run_certificate(domains, &txn, host, domain_id).await?;
    txn.commit().await.expect("commit");
    Ok(undone)
}

/// The neighbour of an undo without a recorded id: the run's row was
/// deleted, and an operator re-created the name (now stored in
/// lowercase). The old journal names the host exactly as the
/// replacement is stored, yet undo keeps the replacement and its
/// certificate.
#[tokio::test]
async fn undo_without_an_id_keeps_a_recreated_replacement() {
    let Some((test_db, domains_service)) =
        domains_test_service("reachability undo without an id").await
    else {
        return;
    };
    let db = test_db.db.as_ref();
    let original = domain_row("app.example.test").insert(db).await.unwrap();
    domains::Entity::delete_by_id(original.id)
        .exec(db)
        .await
        .unwrap();
    let replacement = domains_service
        .create_domain("App.Example.TEST", "http-01")
        .await
        .expect("the name is free again");
    assert_eq!(replacement.domain, "app.example.test");
    acme_certificate(&replacement).insert(db).await.unwrap();

    for spelling in ["App.Example.TEST", "app.example.test"] {
        let kept = kept_reason(undo_certificate(db, &domains_service, spelling, None).await);
        assert!(kept.contains("cannot tell"), "{kept}");
    }
    assert!(row_exists(db, replacement.id).await);
    assert_eq!(certificate_names(db).await, vec!["app.example.test"]);
}

/// An import committing while undo removes the run's row: undo either
/// sees the imported certificate, or deletes nothing that changed since
/// it read the row. Here the import holds the row when undo starts, and
/// commits while undo waits for it; the imported certificate and key
/// survive and undo says why it kept them.
#[tokio::test]
async fn undo_never_deletes_a_certificate_imported_while_it_runs() {
    use sea_orm::{
        ActiveModelTrait, ActiveValue::Set, ConnectionTrait, Statement, TransactionTrait,
    };

    let Some((test_db, domains_service)) =
        domains_test_service("reachability undo racing an import").await
    else {
        return;
    };
    let domains_service = Arc::new(domains_service);
    let db = test_db.db.clone();
    let created = domain_row("race.example.test")
        .insert(db.as_ref())
        .await
        .unwrap();

    // The import, holding the row's lock until it commits.
    let import = db.begin().await.unwrap();
    let mut active: domains::ActiveModel = created.clone().into();
    active.verification_method = Set("manual".to_string());
    active.status = Set("active".to_string());
    active.certificate = Set(Some("IMPORTED CERT".to_string()));
    active.private_key = Set(Some("IMPORTED KEY".to_string()));
    active.updated_at = Set(chrono::Utc::now());
    active.update(&import).await.unwrap();

    let undo = {
        let domains_service = domains_service.clone();
        let id = created.id;
        let db = db.clone();
        tokio::spawn(async move {
            undo_certificate(db.as_ref(), &domains_service, "race.example.test", Some(id)).await
        })
    };
    // Wait until undo is blocked on the row the import holds, so the
    // import commits between undo reading the row and deleting it.
    let mut blocked = false;
    for _ in 0..200 {
        let waiting = db
            .query_one(Statement::from_string(
                db.get_database_backend(),
                "SELECT count(*)::int4 AS n FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND query ILIKE '%domains%'",
            ))
            .await
            .unwrap()
            .and_then(|row| row.try_get::<i32>("", "n").ok())
            .unwrap_or(0);
        if waiting > 0 {
            blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(blocked, "undo never waited for the importing transaction");
    import.commit().await.unwrap();

    let kept = kept_reason(undo.await.unwrap());
    assert!(kept.contains("imported"), "{kept}");
    let row = domains::Entity::find_by_id(created.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .expect("the imported row survives");
    assert_eq!(row.verification_method, "manual");
    assert_eq!(row.certificate.as_deref(), Some("IMPORTED CERT"));
    assert_eq!(row.private_key.as_deref(), Some("IMPORTED KEY"));
}

/// #2407: the reachability setup does not order a certificate for an apex
/// the wildcard named after it already lists, and still orders one when
/// that wildcard does not list it.
#[test]
fn a_base_name_wildcard_covers_a_host_only_when_it_lists_it() {
    let certificate_for = |names: &[&str]| {
        let sans: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        let ca = temps_core::node_pki::generate_cluster_ca().expect("cluster CA");
        let csr = temps_core::node_pki::generate_node_keypair_csr(names[0], &sans).expect("csr");
        temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
            .expect("sign")
            .cert_pem
    };
    let now = chrono::Utc::now();
    let listing = certificate_for(&["*.example.com", "example.com"]);
    let omitting = certificate_for(&["*.example.com"]);

    assert!(active_rows_cover(
        "example.com",
        &[("*.example.com".to_string(), Some(listing), None)],
        Listener::ControlPlane,
        now
    ));
    assert!(!active_rows_cover(
        "example.com",
        &[("*.example.com".to_string(), Some(omitting), None)],
        Listener::ControlPlane,
        now
    ));
    assert!(!active_rows_cover(
        "example.com",
        &[],
        Listener::ControlPlane,
        now
    ));
    // The host's own row and the covering wildcard need no such check.
    assert!(active_rows_cover(
        "example.com",
        &[("example.com".to_string(), Some("CERT".to_string()), None)],
        Listener::ControlPlane,
        now
    ));
    assert!(active_rows_cover(
        "app.example.com",
        &[("*.example.com".to_string(), None, None)],
        Listener::ControlPlane,
        now
    ));

    // A worker is only sent the certificate named like the address, so a
    // wildcard, of either kind, never spares it an order.
    let listing = certificate_for(&["*.example.com", "example.com"]);
    assert!(!active_rows_cover(
        "example.com",
        &[("*.example.com".to_string(), Some(listing), None)],
        Listener::Worker,
        now
    ));
    assert!(!active_rows_cover(
        "app.example.com",
        &[("*.example.com".to_string(), None, None)],
        Listener::Worker,
        now
    ));
    assert!(active_rows_cover(
        "app.example.com",
        &[(
            "app.example.com".to_string(),
            Some("CERT".to_string()),
            None
        )],
        Listener::Worker,
        now
    ));

    // An expired certificate covers nothing, whatever its row: an
    // `active_renewal_failed` wildcard keeps that status after it expires.
    let expired = Some(now - chrono::Duration::hours(1));
    let current = Some(now + chrono::Duration::days(30));
    let listing = certificate_for(&["*.example.com", "example.com"]);
    for (domain, host) in [
        ("*.example.com", "example.com"),
        ("*.example.com", "app.example.com"),
        ("app.example.com", "app.example.com"),
    ] {
        let row = |expires| vec![(domain.to_string(), Some(listing.clone()), expires)];
        assert!(
            !active_rows_cover(host, &row(expired), Listener::ControlPlane, now),
            "{domain} for {host}"
        );
        assert!(
            active_rows_cover(host, &row(current), Listener::ControlPlane, now),
            "{domain} for {host}"
        );
    }
    assert!(!active_rows_cover(
        "app.example.com",
        &[(
            "app.example.com".to_string(),
            Some("CERT".to_string()),
            expired
        )],
        Listener::Worker,
        now
    ));

    // The host's own record that covers nothing is renewed, never
    // created again: expired, or in a state that is not active.
    let row = |domain: &str, expires, status: &str| {
        (
            domain.to_string(),
            Some("CERT".to_string()),
            expires,
            status.to_string(),
        )
    };
    for listener in [Listener::ControlPlane, Listener::Worker] {
        assert_eq!(
            certificate_state_of(
                "app.example.com",
                &[row("app.example.com", expired, "active_renewal_failed")],
                listener,
                now
            ),
            CertificateState::Recorded
        );
        assert_eq!(
            certificate_state_of(
                "app.example.com",
                &[row("app.example.com", None, "failed")],
                listener,
                now
            ),
            CertificateState::Recorded
        );
        assert_eq!(
            certificate_state_of(
                "app.example.com",
                &[row("app.example.com", current, "active")],
                listener,
                now
            ),
            CertificateState::Covered
        );
        assert_eq!(
            certificate_state_of("app.example.com", &[], listener, now),
            CertificateState::Missing
        );
    }
    // The listener serves the host's own certificate first, expired or
    // not: a valid wildcard beside it covers nothing, and the expired
    // one is renewed.
    let wildcard = {
        let sans = vec!["*.example.com".to_string(), "example.com".to_string()];
        let ca = temps_core::node_pki::generate_cluster_ca().expect("cluster CA");
        let csr = temps_core::node_pki::generate_node_keypair_csr(&sans[0], &sans).expect("csr");
        temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
            .expect("sign")
            .cert_pem
    };
    for (host, wildcard_name) in [
        ("app.example.com", "*.example.com"),
        ("example.com", "*.example.com"),
    ] {
        let rows = [
            row(host, expired, "active_renewal_failed"),
            (
                wildcard_name.to_string(),
                Some(wildcard.clone()),
                current,
                "active".to_string(),
            ),
        ];
        assert_eq!(
            certificate_state_of(host, &rows, Listener::ControlPlane, now),
            CertificateState::Recorded,
            "{host}"
        );
        // Without a certificate of its own, the wildcard is what it is
        // served.
        let mut pending = rows.clone();
        pending[0].1 = None;
        pending[0].3 = "pending".to_string();
        assert_eq!(
            certificate_state_of(host, &pending, Listener::ControlPlane, now),
            CertificateState::Covered,
            "{host}"
        );
    }
    // A wildcard alone is no record of the host's.
    assert_eq!(
        certificate_state_of(
            "app.example.com",
            &[row("*.example.com", expired, "active_renewal_failed")],
            Listener::ControlPlane,
            now
        ),
        CertificateState::Missing
    );
}

/// An expired certificate whose key is missing is never served, so the
/// wildcard beside it covers the host and nothing is ordered; alone it is
/// still the host's record.
#[tokio::test]
async fn a_certificate_without_its_key_does_not_hide_the_wildcard() {
    use sea_orm::{ActiveModelTrait, Set};
    let Some((test_db, _)) =
        domains_test_service("a_certificate_without_its_key_does_not_hide_the_wildcard").await
    else {
        return;
    };
    let db = test_db.connection();
    let now = Utc::now();
    let row = |name: &str, key: Option<&str>, days: i64| temps_entities::domains::ActiveModel {
        status: Set("active".to_string()),
        certificate: Set(Some("CERT".to_string())),
        private_key: Set(key.map(str::to_string)),
        expiration_time: Set(Some(now + chrono::Duration::days(days))),
        ..domain_row(name)
    };
    let state = || certificate_state_in(db, "app.example.com", Listener::ControlPlane, now);
    row("app.example.com", None, -1)
        .insert(db)
        .await
        .expect("the row without a key");
    assert_eq!(state().await, Ok(CertificateState::Recorded));

    row("*.example.com", Some("KEY"), 30)
        .insert(db)
        .await
        .expect("the wildcard");

    assert_eq!(state().await, Ok(CertificateState::Covered));
}

/// A report built from an earlier consent describes that consent's
/// listener (a consent moved from address A to B): planning must not use
/// A, however late the report was written, so node 0 counts as not
/// having applied the consent until it reports on B.
#[test]
fn node_0_reports_of_another_consent_are_not_planned_on() {
    let at = |t: &str| {
        chrono::DateTime::parse_from_rfc3339(t)
            .unwrap()
            .with_timezone(&chrono::Utc)
    };
    let consent_a = at("2026-11-24T09:00:00Z");
    let consent = temps_config::private_ingress::PrivateIngressConsent {
        listen: "10.8.0.2".into(),
        admit: vec![],
        tailscale_serve: false,
        updated_at: at("2026-11-24T10:00:00Z"),
    };
    let row = |https: &str, answers: Option<chrono::DateTime<chrono::Utc>>, written: &str| {
        let mut listening = serde_json::json!({
            "https": https,
            "admit": ["10.8.0.0/24"],
        });
        if let Some(answers) = answers {
            listening[temps_core::private_ingress::REPORT_CONSENT_AT_KEY] =
                serde_json::json!(answers);
        }
        node_public_ingress::Model {
            node_id: 0,
            listen_address: None,
            http_port: 80,
            https_port: 443,
            public_address: None,
            interfaces: None,
            listening: Some(listening),
            mode: Some("private".into()),
            last_check: None,
            private_checks: None,
            tailscale: None,
            checked_at: None,
            created_at: at(written),
            updated_at: at(written),
        }
    };
    let not_applied = |fact: PrivateWorkerFact| {
        assert_eq!(fact.listener, None);
        assert_eq!(fact.ready(), None);
        assert!(fact
            .error
            .as_deref()
            .unwrap_or("")
            .contains("has not reported applying"));
    };
    // Written before B, about A.
    not_applied(
        control_plane_private_fact(
            Some(&consent),
            Some(&row(
                "10.8.0.1:443",
                Some(consent_a),
                "2026-11-24T09:59:59Z",
            )),
        )
        .expect("consent exists"),
    );
    // Written after B by a pass that read A: still about A.
    not_applied(
        control_plane_private_fact(
            Some(&consent),
            Some(&row(
                "10.8.0.1:443",
                Some(consent_a),
                "2026-11-24T10:00:01Z",
            )),
        )
        .expect("consent exists"),
    );
    // A report that answers no consent (an earlier version wrote it).
    not_applied(
        control_plane_private_fact(
            Some(&consent),
            Some(&row("10.8.0.1:443", None, "2026-11-24T10:00:01Z")),
        )
        .expect("consent exists"),
    );
    let fresh = control_plane_private_fact(
        Some(&consent),
        Some(&row(
            "10.8.0.2:443",
            Some(consent.updated_at),
            "2026-11-24T10:00:01Z",
        )),
    )
    .expect("consent exists");
    assert_eq!(fresh.ready(), Some("10.8.0.2".parse().unwrap()));
    assert_eq!(fresh.admit.as_deref(), Some("10.8.0.0/24"));
    assert!(control_plane_private_fact(
        None,
        Some(&row(
            "10.8.0.2:443",
            Some(consent.updated_at),
            "2026-11-24T10:00:01Z"
        ))
    )
    .is_none());
}

/// After consent is withdrawn or changed, serving stops at once while
/// the old row 0, with its matching listener and passing inside check,
/// is still in the table until the loop's next pass. The address status
/// must not read it as bound.
#[test]
fn node_0_status_trusts_only_the_report_of_the_current_consent() {
    let at = |t: &str| {
        chrono::DateTime::parse_from_rfc3339(t)
            .unwrap()
            .with_timezone(&chrono::Utc)
    };
    let old_consent = at("2026-11-24T09:00:00Z");
    let new_consent = at("2026-11-24T10:00:00Z");
    let row = node_public_ingress::Model {
        node_id: temps_core::CONTROL_PLANE_NODE_ID,
        listen_address: None,
        http_port: 80,
        https_port: 443,
        public_address: None,
        interfaces: None,
        listening: Some(serde_json::json!({
            "https": "10.8.0.1:443",
            "admit": ["10.8.0.0/24"],
            (temps_core::private_ingress::REPORT_CONSENT_AT_KEY): old_consent,
        })),
        mode: Some("private".into()),
        last_check: None,
        private_checks: Some(serde_json::json!([{
            "address_id": "custom:1",
            "listener": "10.8.0.1",
            "outcome": "passed",
            "message": "",
            "received_at": old_consent,
        }])),
        tailscale: None,
        checked_at: None,
        created_at: old_consent,
        updated_at: old_consent,
    };
    let binding = PrivateBinding {
        address_id: "custom:1".into(),
        range: Some("10.8.0.0/24".into()),
        node_id: Some(temps_core::CONTROL_PLANE_NODE_ID),
        listener: Some("10.8.0.1".into()),
        via: None,
        service: None,
    };
    let facts = |row: Option<&node_public_ingress::Model>| {
        private_facts_of(
            &binding,
            temps_core::CONTROL_PLANE_NODE_ID,
            None,
            row,
            old_consent,
        )
    };
    // Under the consent it answers, the row says the address is bound.
    let current = current_control_plane_report(row.clone(), Some(old_consent));
    assert!(current.is_some());
    assert_eq!(facts(current.as_ref()).bound, Ok(()));
    // Withdrawn, or replaced by a newer consent: the row is not read.
    for consent_at in [None, Some(new_consent)] {
        let current = current_control_plane_report(row.clone(), consent_at);
        assert!(current.is_none(), "{consent_at:?}");
        let bound = facts(current.as_ref()).bound;
        assert!(
            bound
                .as_ref()
                .is_err_and(|e| e.contains("under its current consent")),
            "{bound:?}"
        );
    }
}

fn run_row(journal: Value, steps: Value) -> reachability_runs::Model {
    let now = Utc::now();
    reachability_runs::Model {
        id: 7,
        project_id: Some(1),
        environment_id: Some(1),
        kind: "apply".into(),
        audience: "public".into(),
        address: Some("app.example.com".into()),
        option: "tunnel".into(),
        plan_id: None,
        state: "interrupted".into(),
        steps,
        journal,
        context: serde_json::json!({}),
        undo: None,
        error: None,
        live_url: None,
        created_by: None,
        created_at: now,
        updated_at: now,
        finished_at: None,
    }
}

/// A journal or step list a newer Temps wrote is refused before
/// anything is written back, never read as empty and saved.
#[test]
fn a_run_a_newer_temps_wrote_is_refused_not_emptied() {
    let unknown = serde_json::json!([{
        "key": "run7/future/app.example.com",
        "intent": { "type": "a_future_intent", "hostname": "app.example.com" },
        "state": "done"
    }]);
    assert!(stored_journal(&unknown).is_err());
    let row = run_row(unknown.clone(), serde_json::json!([]));
    // Shown, it reads as empty; changed, it is refused.
    assert!(record_of(&row).journal.is_empty());
    let error = record_to_change(&row).expect_err("refused");
    assert!(
        matches!(&error, ReachabilityError::Conflict(m) if m.contains("newer version of Temps")),
        "{error}"
    );
    let steps = serde_json::json!([{ "kind": "a_future_step", "label": "x", "status": "done" }]);
    assert!(record_to_change(&run_row(serde_json::json!([]), steps.clone())).is_err());
    // Recovery refuses either before it marks the run recovering: a
    // known journal does not carry an unknown step list through.
    assert!(journal_to_recover(&row).is_err());
    let known_journal = serde_json::json!([]);
    assert!(stored_journal(&known_journal).is_ok());
    let error = journal_to_recover(&run_row(known_journal, steps)).expect_err("refused");
    assert!(
        matches!(&error, ReachabilityError::Conflict(m) if m.contains("step list")),
        "{error}"
    );
    // What this Temps wrote reads back.
    let record =
        record_to_change(&run_row(serde_json::json!([]), serde_json::json!([]))).expect("readable");
    assert!(record.journal.is_empty() && record.steps.is_empty());
    assert!(
        journal_to_recover(&run_row(serde_json::json!([]), serde_json::json!([])))
            .is_ok_and(|journal| journal.is_empty())
    );
}

#[test]
fn a_wildcard_is_never_made_signed_in() {
    let signed_in = AddressAudience::signed_in(GateKind::Temps, None);
    let error = refuse_signed_in_wildcard("*.example.com", &signed_in)
        .expect_err("a wildcard has no single callback host");
    assert!(error.contains("*.example.com is a wildcard"), "{error}");
    assert!(refuse_signed_in_wildcard("app.example.com", &signed_in).is_ok());
    // Public and private wildcards are unchanged.
    assert!(refuse_signed_in_wildcard("*.example.com", &AddressAudience::public()).is_ok());
}

/// An environment domain stored as the bare label under the preview
/// domain is the same address `gather` expands it to, so lookups by
/// address have to try the label too.
#[test]
fn preview_labels_round_trip_with_their_expansion() {
    let preview = "apps.example.test";
    let host = expand_environment_domain("shop", preview);
    assert_eq!(preview_label(&host, preview).as_deref(), Some("shop"));
    assert_eq!(
        names_with_preview_labels(&[host.clone(), "other.example.com".into()], preview),
        vec![host, "other.example.com".to_string(), "shop".to_string()]
    );
    // Deeper names, other domains and an unset preview domain have no
    // label form.
    assert_eq!(preview_label("a.shop.apps.example.test", preview), None);
    assert_eq!(preview_label("shop.example.com", preview), None);
    assert_eq!(preview_label("shop.apps.example.test", ""), None);
    assert_eq!(
        expand_environment_domain("Shop.Example.COM.", preview),
        "shop.example.com"
    );
}

/// ADR 065 D9: a Cloudflare Access address stays on its tunnel even
/// when its environment domain row holds only the label.
#[tokio::test]
async fn an_access_address_stored_as_a_label_is_not_moved_off_its_tunnel() {
    use sea_orm::{ActiveModelTrait, Set};

    let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
        eprintln!("Docker/Postgres unavailable; skipping");
        return;
    };
    let db = test_db.connection_arc();
    let preview = "apps.example.test";
    let server = temps_config::ServerConfig::new(
        "127.0.0.1:0".to_string(),
        test_db.database_url.clone(),
        None,
        None,
    )
    .expect("server config");
    let config = Arc::new(ConfigService::new(Arc::new(server), db.clone()));
    let mut settings = config.get_settings().await.expect("settings");
    settings.preview_domain = preview.to_string();
    config
        .update_settings(settings)
        .await
        .expect("save settings");

    let now = Utc::now();
    let project = projects::ActiveModel {
        name: Set("Access label".into()),
        repo_name: Set("access-label".into()),
        repo_owner: Set("owner".into()),
        slug: Set("access-label".into()),
        preset: Set(temps_entities::preset::Preset::NextJs),
        directory: Set("/".into()),
        main_branch: Set("main".into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("project");
    let environment = environments::ActiveModel {
        project_id: Set(project.id),
        name: Set("production".into()),
        slug: Set("production".into()),
        subdomain: Set("access-label-production".into()),
        host: Set(String::new()),
        upstreams: Set(Default::default()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("environment");
    environment_domains::ActiveModel {
        environment_id: Set(environment.id),
        domain: Set("shop".into()),
        audience: Set(temps_entities::audience::SIGNED_IN.into()),
        gate: Set(Some(
            temps_entities::audience::GATE_CLOUDFLARE_ACCESS.into(),
        )),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("label-form environment domain");

    let encryption = Arc::new(
        temps_core::EncryptionService::new("0123456789abcdef0123456789abcdef").expect("key"),
    );
    let providers = Arc::new(temps_dns::DnsProviderService::new(
        db.clone(),
        encryption.clone(),
    ));
    let records = Arc::new(temps_dns::ManagedDnsRecordService::new(
        db.clone(),
        providers.clone(),
        encryption.clone(),
    ));
    let ways_in = WaysIn {
        db: db.clone(),
        connectors: Arc::new(IngressConnectorService::new(
            db.clone(),
            encryption,
            providers,
            records,
            Arc::new(temps_routes::CachedPeerTable::new(db.clone())),
        )),
        config,
    };

    let host = expand_environment_domain("shop", preview);
    assert_eq!(
        ways_in.check_move_off(&host).await,
        Err(ACCESS_TUNNEL_ONLY.to_string())
    );
    assert_eq!(
        ways_in.check_move_off("unrelated.example.com").await,
        Ok(())
    );
}

#[tokio::test]
async fn a_cancelled_undo_frees_its_environment() {
    let active = Arc::new(Mutex::new(HashSet::from([7, 8])));
    let undo = {
        let claim = EnvironmentClaim {
            active: Arc::clone(&active),
            probes: Arc::new(Probes::default()),
            environment_id: 7,
        };
        async move {
            // The request goes away while the undo waits here.
            std::future::pending::<()>().await;
            drop(claim);
        }
    };
    let cancelled = tokio::time::timeout(Duration::from_millis(10), undo).await;
    assert!(cancelled.is_err(), "the undo should still be waiting");

    let active = active.lock().expect("active environments");
    assert!(
        !active.contains(&7),
        "a cancelled undo kept its environment busy"
    );
    assert!(
        active.contains(&8),
        "another environment's run was freed too"
    );
}

/// A run holds its environment from the claim, through the writes that
/// record it, to the end of the task that carries it out.
#[tokio::test]
async fn a_run_frees_its_environment_however_it_ends() {
    let active = Arc::new(Mutex::new(HashSet::new()));
    let probes = Arc::new(Probes::default());
    let take = || EnvironmentClaim::take(&active, &probes, 7).expect("lock");

    // Cancelled with its request while it is being recorded.
    let claim = take().expect("free");
    assert!(take().is_none(), "one run at a time");
    let start = async move {
        std::future::pending::<()>().await;
        drop(claim);
    };
    assert!(tokio::time::timeout(Duration::from_millis(10), start)
        .await
        .is_err());

    // A write fails before the run starts.
    let start = {
        let claim = take().expect("a cancelled start kept its environment busy");
        async move {
            let _claim = claim;
            Err::<(), _>("the database went away")
        }
    };
    assert!(start.await.is_err());

    // The task carrying it out panics.
    let claim = take().expect("a failed start kept its environment busy");
    let run = tokio::spawn(async move {
        let _claim = claim;
        panic!("a step panicked");
    });
    assert!(run.await.is_err());
    assert!(take().is_some(), "a panicked run kept its environment busy");
}

/// A run cancelled after its row was written leaves the row `running`
/// with nothing carrying it: the next one waits for the reconciler.
#[tokio::test]
async fn an_environment_with_an_unfinished_run_nothing_carries_is_not_claimed() {
    let active = Arc::new(Mutex::new(HashSet::new()));
    let probes = Arc::new(Probes::default());
    for state in UNFINISHED {
        assert!(RunState::parse(state).is_active(), "{state}");
        let mut orphan = run_row(serde_json::json!([]), serde_json::json!([]));
        orphan.state = state.to_string();
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![orphan]])
            .into_connection();
        let refused = EnvironmentClaim::for_run(&db, &active, &probes, 1, "busy")
            .await
            .err();
        assert!(
            matches!(
                &refused,
                Some(ReachabilityError::Conflict(why)) if why.starts_with(RECOVERING)
            ),
            "{state}: {refused:?}"
        );
        // Not kept: the reconciler skips an environment something holds.
        assert!(active.lock().expect("lock").is_empty(), "{state}");
    }

    // Once it is settled the environment is free, and held while one runs.
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_results([Vec::<reachability_runs::Model>::new()])
        .into_connection();
    let claim = EnvironmentClaim::for_run(&db, &active, &probes, 1, "busy")
        .await
        .expect("free");
    let refused = EnvironmentClaim::for_run(&db, &active, &probes, 1, "busy")
        .await
        .err();
    assert!(
        matches!(&refused, Some(ReachabilityError::Conflict(why)) if why == "busy"),
        "{refused:?}"
    );
    drop(claim);
    let log = format!("{:?}", db.into_transaction_log());
    for state in UNFINISHED {
        assert!(log.contains(state), "{log}");
    }
}

/// Someone may apply a plan because the address already is for whom the plan
/// says, which takes no confirmation. When another setup restricts it to one
/// team before the plan starts, starting it would let everyone back in
/// unconfirmed: it is refused, and nothing is written.
#[tokio::test]
async fn a_plan_never_starts_over_an_audience_nobody_checked() {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    use temps_core::gate::GateAllowList;
    let Some((test_db, service)) =
        reachability_service("a_plan_never_starts_over_an_audience_nobody_checked").await
    else {
        return;
    };
    let db = test_db.connection();
    let (project_id, environment_id) = seed_environment(db, "checked-audience").await;
    let mut worker = seed_worker(db, "edge", "10.0.0.8")
        .await
        .into_active_model();
    worker.status = Set("active".into());
    worker.public_ingress_enabled = Set(true);
    worker.public_ingress_running = Set(Some(true));
    let worker = worker.update(db).await.expect("worker");
    node_public_ingress::ActiveModel {
        node_id: Set(worker.id),
        public_address: Set(Some("9.9.9.9".into())),
        listening: Set(Some(serde_json::json!({ "http": "0.0.0.0:80" }))),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("ingress");
    let host = "myapp.example.com";
    let everyone = AddressAudience::signed_in(GateKind::Temps, None);
    let one_team = AddressAudience::signed_in(
        GateKind::Temps,
        Some(GateAllowList {
            teams: vec![3],
            ..GateAllowList::default()
        }),
    );
    let set = |id: i32, audience: AddressAudience| async move {
        let row = project_custom_domains::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("query")
            .expect("address");
        let current = address_audience_of(&row);
        let mut row = row.into_active_model();
        set_address_audience_on(&mut row, &current, &audience);
        row.update(db).await.expect("audience");
    };
    let attached = seed_custom_domain(db, project_id, environment_id, host).await;
    set(attached.id, everyone.clone()).await;

    let plan = service
        .plan(
            project_id,
            environment_id,
            PlanRequest {
                audience: Audience::SignedIn,
                address: Some(host.into()),
                gate: None,
                principals: Vec::new(),
            },
            None,
        )
        .await
        .expect("plan");
    let plan_id = plan.plan_id.clone().expect("a stored plan");
    let option = PlanOptionKind::DirectManualDns;
    assert!(
        plan.options.iter().any(|o| o.kind == option),
        "{:?} {:?}",
        plan.options,
        plan.blocked
    );
    let checked = service
        .audience_change(
            project_id,
            environment_id,
            &plan_id,
            option,
            &Default::default(),
        )
        .await
        .expect("audience")
        .expect("the plan sets who the address is for");
    assert_eq!(
        checked,
        (host.to_string(), everyone.clone(), everyone.clone()),
        "nothing to confirm"
    );

    // The plan's own address is the one checked, whatever address the
    // answers name: that is the one an apply changes.
    let other = seed_custom_domain(db, project_id, environment_id, "other.example.com").await;
    set(other.id, one_team.clone()).await;
    let naming_another = service
        .audience_change(
            project_id,
            environment_id,
            &plan_id,
            option,
            &[(FIELD_ADDRESS.to_string(), "other.example.com".into())].into(),
        )
        .await
        .expect("audience");
    assert_eq!(naming_another.as_ref(), Some(&checked));
    other.into_active_model().delete(db).await.expect("detach");

    set(attached.id, one_team.clone()).await;
    let request = || ApplyRequest {
        plan_id: plan_id.clone(),
        option,
        answers: Default::default(),
        confirmed: true,
    };
    for checked in [Some(&checked), None] {
        let refused = service
            .apply(project_id, environment_id, request(), checked, None, None)
            .await
            .expect_err("nobody confirmed widening it");
        assert!(
            matches!(&refused, ReachabilityError::Conflict(why)
                if why.contains("changed while this was being applied")),
            "{refused:?}"
        );
    }
    let environment = environments::Entity::find_by_id(environment_id)
        .one(db)
        .await
        .expect("query")
        .expect("environment");
    assert_eq!(
        service
            .current_audience(&environment, host)
            .await
            .expect("audience"),
        one_team
    );
    let runs = reachability_runs::Entity::find()
        .all(db)
        .await
        .expect("runs");
    assert!(runs.is_empty(), "{runs:?}");
}

/// Who an address is for is only told to the project and environment it is
/// attached to. Once it moves to another one, the refusal says that much and
/// nothing about whom the new owner admits.
#[tokio::test]
async fn an_address_that_moved_never_tells_whom_its_new_owner_admits() {
    use sea_orm::{ActiveModelTrait, IntoActiveModel};
    use temps_core::gate::GateAllowList;
    let Some((test_db, service)) =
        reachability_service("an_address_that_moved_never_tells_whom_its_new_owner_admits").await
    else {
        return;
    };
    let db = test_db.connection();
    let (mine, my_environment) = seed_environment(db, "address-before").await;
    let (theirs, their_environment) = seed_environment(db, "address-after").await;
    let host = "moved.example.com";
    let team = AddressAudience::signed_in(
        GateKind::Temps,
        Some(GateAllowList {
            teams: vec![3],
            ..GateAllowList::default()
        }),
    );
    let row = seed_custom_domain(db, theirs, their_environment, host).await;
    let current = address_audience_of(&row);
    let mut row = row.into_active_model();
    set_address_audience_on(&mut row, &current, &team);
    row.update(db).await.expect("audience");
    let environment = |id: i32| async move {
        environments::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("query")
            .expect("environment")
    };

    let refused = service
        .current_audience(&environment(my_environment).await, host)
        .await
        .expect_err("it is another project's");
    let ReachabilityError::Conflict(why) = &refused else {
        panic!("{refused:?}");
    };
    assert!(why.contains("another project or environment"), "{why}");
    assert!(!why.contains(&team.describe()), "{why}");
    assert_ne!(mine, theirs);

    let owners = service
        .current_audience(&environment(their_environment).await, host)
        .await
        .expect("its owner");
    assert_eq!(owners, team);
}

/// The address moves to another project, which admits its own people, while
/// the list is being read for the project it was with. The answer is the list
/// it had then, never the new owner's.
#[tokio::test]
async fn an_address_that_moves_while_it_is_read_never_shows_the_new_owners_list() {
    use crate::reachability::principals;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Set, TransactionTrait};
    use temps_core::tailnet::{PrincipalKind, TailnetPrincipal};
    let Some((test_db, service)) = reachability_service(
        "an_address_that_moves_while_it_is_read_never_shows_the_new_owners_list",
    )
    .await
    else {
        return;
    };
    let db = test_db.connection();
    let (mine, my_environment) = seed_environment(db, "list-before").await;
    let (theirs, their_environment) = seed_environment(db, "list-after").await;
    let host = "moving.example.com";
    let person = |login: &str| TailnetPrincipal {
        kind: PrincipalKind::Login,
        value: login.to_string(),
    };
    let row = seed_custom_domain(db, mine, my_environment, host).await;
    let address = private_address_id(true, row.id);
    let mut row = row.into_active_model();
    row.audience = Set(Audience::TailnetUsers.as_str().to_string());
    row.private_via = Set(Some("tailscale_serve".into()));
    let row = row.update(db).await.expect("audience");
    principals::replace(db, &address, &[person("mine@example.com")])
        .await
        .expect("my list");
    let environment = environments::Entity::find_by_id(my_environment)
        .one(db)
        .await
        .expect("query")
        .expect("environment");

    // The move holds the lists, so the read stops between the two queries.
    let moving = db.begin().await.expect("transaction");
    moving
        .execute_unprepared("LOCK TABLE address_tailnet_principals IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("lock");
    let read = service.current_audience(&environment, host);
    let moves = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let mut row = row.into_active_model();
        row.project_id = Set(theirs);
        row.environment_id = Set(their_environment);
        row.update(&moving).await.expect("move");
        principals::replace(&moving, &address, &[person("theirs@example.com")])
            .await
            .expect("their list");
        moving.commit().await.expect("commit");
    };
    let (read, ()) = tokio::join!(read, moves);

    let admitted = read.expect("it was still mine").principals;
    assert_eq!(admitted, [person("mine@example.com")]);
}

/// What was checked has to be about this address, and still true.
#[test]
fn only_the_audience_that_was_checked_may_be_changed() {
    let public = AddressAudience::public();
    let signed_in = AddressAudience::signed_in(GateKind::Temps, None);
    let checked = |host: &str| (host.to_string(), public.clone(), signed_in.clone());
    let mine = checked("myapp.example.com");
    let other = checked("other.example.com");
    assert!(still_as_checked("myapp.example.com", &public, Some(&mine)).is_ok());
    for (now, checked) in [
        (&signed_in, Some(&mine)),
        (&public, Some(&other)),
        (&public, None),
    ] {
        assert!(still_as_checked("myapp.example.com", now, checked).is_err());
    }
}
