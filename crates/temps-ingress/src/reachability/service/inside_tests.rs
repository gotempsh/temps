// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A judged address is opened from this server, with this instance's own
//! ports, and not while its environment is asleep.

use std::sync::atomic::{AtomicUsize, Ordering};

use sea_orm::sea_query::Expr;
use temps_core::environment_address::ReachExtent;
use temps_core::probe_auth;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::super::internal_check::LinkBase;
use super::super::model::InternalState;
use super::tests::{reachability_service_on, seed_environment, INTERFACE};
use super::*;

const HOST: &str = "hello.localhost";

/// Answer every request the way the proxy does for a running app, and count
/// them.
fn serve_app(listener: TcpListener) -> Arc<AtomicUsize> {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte).await {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            if head.is_empty() {
                continue;
            }
            count.fetch_add(1, Ordering::SeqCst);
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{}: application\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                probe_auth::RESPONSE_SOURCE_HEADER
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    asked
}

async fn judge_host(
    service: &ReachabilityService,
    environment_id: i32,
    deployed: bool,
) -> AddressReachability {
    let input = AddressInput {
        address: HOST.to_string(),
        audience: Audience::Public,
        source: AddressSource::CustomDomain,
        custom_domain_id: None,
        private: None,
    };
    service
        .judge(
            environment_id,
            &[input],
            &[],
            deployed,
            "production",
            ProbeMode::Fresh,
        )
        .await
        .remove(0)
}

async fn put_to_sleep(db: &sea_orm::DatabaseConnection, environment_id: i32) {
    environments::Entity::update_many()
        .col_expr(environments::Column::Sleeping, Expr::value(true))
        .filter(environments::Column::Id.eq(environment_id))
        .exec(db)
        .await
        .expect("asleep");
}

#[tokio::test]
async fn a_judged_address_is_opened_from_this_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let asked = serve_app(listener);
    let Some((test_db, service)) = reachability_service_on(
        "a_judged_address_is_opened_from_this_server",
        &address.to_string(),
        None,
    )
    .await
    else {
        return;
    };
    let (_, environment_id) = seed_environment(test_db.db.as_ref(), "inside").await;

    // Nothing is deployed: there is no app to open.
    let idle = judge_host(&service, environment_id, false).await;
    assert_eq!(idle.internal, None);
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    let judged = judge_host(&service, environment_id, true).await;
    let inside = judged.internal.expect("opened from this server");
    assert_eq!(inside.state, InternalState::Reachable, "{}", inside.reason);
    assert_eq!(
        inside.url.as_deref(),
        Some(format!("http://{HOST}:{}/", address.port()).as_str()),
        "at the port the proxy listens on"
    );
    assert_eq!(judged.extent, Some(ReachExtent::ThisComputer));
    assert_ne!(
        judged.state,
        super::super::model::ReachState::Reachable,
        "it is not said to be open from the internet"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// Asking would wake it.
#[tokio::test]
async fn a_sleeping_environment_is_judged_without_being_asked() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address").to_string();
    let asked = serve_app(listener);
    let Some((test_db, service)) = reachability_service_on(
        "a_sleeping_environment_is_judged_without_being_asked",
        &address,
        None,
    )
    .await
    else {
        return;
    };
    let (_, environment_id) = seed_environment(test_db.db.as_ref(), "asleep").await;
    put_to_sleep(test_db.db.as_ref(), environment_id).await;

    let judged = judge_host(&service, environment_id, true).await;
    let inside = judged.internal.expect("said that it was not checked");
    assert_eq!(inside.state, InternalState::NotChecked);
    assert_eq!(judged.extent, None);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_address_is_asked_where_this_instance_answers() {
    let Some((test_db, service)) = reachability_service_on(
        "an_address_is_asked_where_this_instance_answers",
        "0.0.0.0:8080",
        Some("0.0.0.0:8443"),
    )
    .await
    else {
        return;
    };
    let (_, environment_id) = seed_environment(test_db.db.as_ref(), "targets").await;
    let targets = || async {
        service
            .internal_targets(environment_id, ProbeMode::Fresh)
            .await
            .expect("targets")
    };

    let fresh = targets().await;
    assert_eq!(fresh.own, vec![INTERFACE]);
    assert_eq!(
        fresh.link,
        LinkBase {
            https: false,
            port: Some(8080)
        }
    );
    assert_eq!((fresh.http_port, fresh.https_port), (8080, Some(8443)));
    assert!(!fresh.asleep);

    // Behind a NAT: apps are linked with the external URL, and the hosts an
    // administrator named are this server's too.
    let mut settings = service.settings().await.expect("settings");
    settings.external_url = Some("https://10.20.0.5:9443".into());
    settings.edge_target = Some("10.20.0.6".into());
    service
        .deps
        .config
        .update_settings(settings)
        .await
        .expect("saved");
    put_to_sleep(test_db.db.as_ref(), environment_id).await;

    let named = targets().await;
    let ip = |value: &str| value.parse::<IpAddr>().expect("IP");
    assert_eq!(named.own, vec![INTERFACE, ip("10.20.0.6"), ip("10.20.0.5")]);
    assert_eq!(
        named.link,
        LinkBase {
            https: true,
            port: Some(9443)
        }
    );
    assert_eq!((named.http_port, named.https_port), (8080, Some(8443)));
    assert!(named.asleep);
}
