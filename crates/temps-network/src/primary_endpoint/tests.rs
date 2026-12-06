// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use std::net::Ipv4Addr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A stand-in member: greets every connection with its name, then echoes.
async fn member(name: &'static str) -> (Upstream, AbortOnDrop) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                socket.write_all(name.as_bytes()).await.unwrap();
                let mut buf = [0u8; 64];
                loop {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if socket.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    (
        Upstream {
            member: name.to_string(),
            host: "127.0.0.1".to_string(),
            port,
        },
        AbortOnDrop(task),
    )
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn endpoint(listen_port: u16, upstream: Option<&Upstream>) -> PrimaryEndpoint {
    PrimaryEndpoint {
        service_id: 7,
        listen_port,
        upstream: upstream.cloned(),
    }
}

fn quick() -> ForwarderSettings {
    ForwarderSettings {
        connect_timeout: Duration::from_secs(2),
        no_primary_wait: Duration::from_millis(1500),
        max_connections: 16,
    }
}

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// Connect to the endpoint, retrying while its listener starts.
async fn connect(port: u16) -> TcpStream {
    for _ in 0..100 {
        if let Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the endpoint never listened on port {port}");
}

/// The greeting of the member a connection reached.
async fn greeting(stream: &mut TcpStream) -> String {
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("the member greets within 5s")
        .unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Whether the endpoint closed `stream` within `within`.
async fn closed_within(stream: &mut TcpStream, within: Duration) -> bool {
    let mut buf = [0u8; 16];
    matches!(
        tokio::time::timeout(within, stream.read(&mut buf)).await,
        Ok(Ok(0)) | Ok(Err(_))
    )
}

#[tokio::test]
async fn a_switchover_closes_connections_to_the_old_primary_and_new_ones_reach_the_new() {
    let (a, _a) = member("node-1").await;
    let (b, _b) = member("node-2").await;
    let port = free_port();
    let (table, endpoints) = watch::channel(vec![endpoint(port, Some(&a))]);
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, quick());

    let mut before = connect(port).await;
    assert_eq!(greeting(&mut before).await, "node-1");
    before.write_all(b"ping").await.unwrap();
    assert_eq!(
        greeting(&mut before).await,
        "ping",
        "bytes pass through unchanged"
    );

    table.send_replace(vec![endpoint(port, Some(&b))]);

    assert!(
        closed_within(&mut before, Duration::from_secs(2)).await,
        "a pool connection to the demoted member must be closed, not left writing to a standby"
    );
    let mut after = connect(port).await;
    assert_eq!(greeting(&mut after).await, "node-2");
}

#[tokio::test]
async fn no_writable_primary_closes_open_connections_and_new_ones_wait_for_the_next() {
    let (a, _a) = member("node-1").await;
    let (b, _b) = member("node-2").await;
    let port = free_port();
    let (table, endpoints) = watch::channel(vec![endpoint(port, Some(&a))]);
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, quick());
    let mut open = connect(port).await;
    assert_eq!(greeting(&mut open).await, "node-1");

    // The monitor demoted node-1 and has not promoted anyone yet.
    table.send_replace(vec![endpoint(port, None)]);
    assert!(closed_within(&mut open, Duration::from_secs(2)).await);

    let mut waiting = connect(port).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    table.send_replace(vec![endpoint(port, Some(&b))]);
    assert_eq!(
        greeting(&mut waiting).await,
        "node-2",
        "a connection opened mid-switchover is forwarded once the new primary is known"
    );
}

#[tokio::test]
async fn a_connection_is_closed_when_no_primary_appears_in_time() {
    let port = free_port();
    let (_table, endpoints) = watch::channel(vec![endpoint(port, None)]);
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, quick());
    let mut stream = connect(port).await;
    let started = std::time::Instant::now();
    assert!(closed_within(&mut stream, Duration::from_secs(5)).await);
    assert!(
        started.elapsed() >= Duration::from_millis(1000),
        "the connection waits for a primary before giving up (closed after {:?})",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_removed_cluster_stops_listening_and_drops_its_connections() {
    let (a, _a) = member("node-1").await;
    let port = free_port();
    let (table, endpoints) = watch::channel(vec![endpoint(port, Some(&a))]);
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, quick());
    let mut open = connect(port).await;
    assert_eq!(greeting(&mut open).await, "node-1");

    table.send_replace(Vec::new());

    assert!(closed_within(&mut open, Duration::from_secs(2)).await);
    let mut refused = false;
    for _ in 0..50 {
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
        {
            refused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(refused, "the port must be released");
}

#[tokio::test]
async fn a_moved_listen_port_is_served_on_the_new_port() {
    let (a, _a) = member("node-1").await;
    let first = free_port();
    let second = free_port();
    let (table, endpoints) = watch::channel(vec![endpoint(first, Some(&a))]);
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, quick());
    let mut stream = connect(first).await;
    assert_eq!(greeting(&mut stream).await, "node-1");

    table.send_replace(vec![endpoint(second, Some(&a))]);

    let mut moved = connect(second).await;
    assert_eq!(greeting(&mut moved).await, "node-1");
}

#[tokio::test]
async fn connections_over_the_limit_are_closed_at_once() {
    let (a, _a) = member("node-1").await;
    let port = free_port();
    let (_table, endpoints) = watch::channel(vec![endpoint(port, Some(&a))]);
    let settings = ForwarderSettings {
        max_connections: 1,
        ..quick()
    };
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, settings);
    let mut first = connect(port).await;
    assert_eq!(greeting(&mut first).await, "node-1");

    let mut second = connect(port).await;
    assert!(closed_within(&mut second, Duration::from_secs(1)).await);

    drop(first);
    // The permit comes back when the first connection ends.
    let mut third = None;
    for _ in 0..50 {
        let mut stream = connect(port).await;
        let mut buf = [0u8; 16];
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buf)).await
        {
            if n > 0 {
                third = Some(String::from_utf8_lossy(&buf[..n]).into_owned());
                break;
            }
        }
    }
    assert_eq!(third.as_deref(), Some("node-1"));
}

#[tokio::test]
async fn a_port_in_use_is_retried_and_does_not_block_other_clusters() {
    let (a, _a) = member("node-1").await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = taken.local_addr().unwrap().port();
    let free = free_port();
    let (_table, endpoints) = watch::channel(vec![
        PrimaryEndpoint {
            service_id: 1,
            listen_port: busy_port,
            upstream: Some(a.clone()),
        },
        PrimaryEndpoint {
            service_id: 2,
            listen_port: free,
            upstream: Some(a.clone()),
        },
    ]);
    let _server = PrimaryEndpointServer::spawn(loopback(), endpoints, quick());
    let mut stream = connect(free).await;
    assert_eq!(greeting(&mut stream).await, "node-1");
}

/// The node reports the ports it actually listens on: a cluster whose port
/// another process holds is not among them, so its apps are not given the
/// endpoint while the others are.
#[tokio::test]
async fn the_node_publishes_only_the_ports_it_listens_on() {
    let (a, _a) = member("node-1").await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy_port = taken.local_addr().unwrap().port();
    let free = free_port();
    let (_table, endpoints) = watch::channel(vec![
        PrimaryEndpoint {
            service_id: 1,
            listen_port: busy_port,
            upstream: Some(a.clone()),
        },
        PrimaryEndpoint {
            service_id: 2,
            listen_port: free,
            upstream: Some(a),
        },
    ]);
    let slot = NodeEndpointSlot::new();
    slot.publish(EndpointState::Served(loopback()));
    let task = tokio::spawn(manage(loopback(), endpoints, quick(), Some(slot.clone())));
    tokio::time::timeout(Duration::from_secs(5), async {
        while slot.listening_ports() != vec![free] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the free port is reported within 5s");
    assert!(slot.listens_on(free));
    assert!(!slot.listens_on(busy_port));
    task.abort();
}

/// A node that starts enforcing network policy closes its endpoints and
/// the connections through them at once, even with the targets it was last
/// given (the control plane may be unreachable), and serves them again when
/// it stops.
#[tokio::test]
async fn enforcing_network_policy_closes_the_endpoints_whatever_the_node_was_given() {
    let (a, _a) = member("node-1").await;
    let port = free_port();
    let (_table, endpoints) = watch::channel(vec![endpoint(port, Some(&a))]);
    let slot = NodeEndpointSlot::new();
    slot.publish(EndpointState::Served(loopback()));
    let task = tokio::spawn(manage(loopback(), endpoints, quick(), Some(slot.clone())));
    let mut open = connect(port).await;
    assert_eq!(greeting(&mut open).await, "node-1");

    slot.set_policy_enforced(true);
    assert!(
        slot.wait_closed(Duration::from_secs(5)).await,
        "the forwarder closes within 5s"
    );
    // Acknowledged only once the connection has finished: it is already
    // closed, not about to be.
    assert!(slot.listening_ports().is_empty());
    assert!(closed_within(&mut open, Duration::from_millis(50)).await);
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err(),
        "nothing listens while the node enforces"
    );

    slot.set_policy_enforced(false);
    let mut again = connect(port).await;
    assert_eq!(greeting(&mut again).await, "node-1");
    assert!(slot.listens_on(port));
    task.abort();
}

/// A node that serves the endpoints but whose forwarder does not carry the
/// change out in time is reported as not closed; one that serves nothing
/// has nothing to close.
#[tokio::test]
async fn waiting_for_the_endpoints_to_close_times_out_or_returns_at_once() {
    let slot = NodeEndpointSlot::new();
    slot.publish(EndpointState::Served(loopback()));
    slot.set_policy_enforced(true);
    assert!(!slot.wait_closed(Duration::from_millis(50)).await);

    let idle = NodeEndpointSlot::new();
    idle.publish(EndpointState::NotServed);
    idle.set_policy_enforced(true);
    assert!(idle.wait_closed(Duration::from_millis(50)).await);
}

#[test]
fn the_table_publishes_each_view_and_wakes_readers_only_on_change() {
    let table = PrimaryEndpointTable::new();
    let mut control_plane = table.control_plane();
    let primary = |host: &str| Upstream {
        member: "orders-node-1".to_string(),
        host: host.to_string(),
        port: 6041,
    };
    let cluster = ClusterPrimary {
        listen_port: 6040,
        control_plane: Some(primary("127.0.0.1")),
        workers: Some(primary("10.0.0.2")),
    };
    table.set(3, cluster.clone());
    assert!(control_plane.has_changed().unwrap());
    assert_eq!(
        *control_plane.borrow_and_update(),
        vec![PrimaryEndpoint {
            service_id: 3,
            listen_port: 6040,
            upstream: Some(primary("127.0.0.1")),
        }]
    );
    assert_eq!(
        table.workers().endpoints[0].upstream,
        Some(primary("10.0.0.2"))
    );

    table.set(3, cluster);
    assert!(
        !control_plane.has_changed().unwrap(),
        "an unchanged primary must not wake the forwarder every reconcile tick"
    );

    table.remove(3);
    assert!(control_plane.has_changed().unwrap());
    assert!(control_plane.borrow_and_update().is_empty());
    assert!(table.workers().endpoints.is_empty());
}

#[test]
fn workers_keep_their_targets_until_the_control_plane_has_loaded_each_cluster() {
    let table = PrimaryEndpointTable::new();
    // Just restarted: nothing is loaded, so a worker changes nothing.
    assert!(!table.workers().loaded);

    // Cluster 3's reconciler started; its monitor has not answered.
    table.expect(3);
    table.mark_loaded();
    let view = table.workers();
    assert!(view.loaded);
    assert!(view.endpoints.is_empty());
    assert_eq!(
        view.pending,
        vec![3],
        "an unanswered cluster is not a deleted one"
    );

    // Its monitor answers: it is known, no longer pending.
    table.set(
        3,
        ClusterPrimary {
            listen_port: 6040,
            control_plane: None,
            workers: None,
        },
    );
    let view = table.workers();
    assert!(view.pending.is_empty());
    assert_eq!(view.endpoints.len(), 1);

    // A cluster already known is not made pending again by a restarted
    // reconciler, and a removed one is neither known nor pending.
    table.expect(3);
    assert!(table.workers().pending.is_empty());
    table.expect(4);
    table.remove(4);
    assert!(table.workers().pending.is_empty());
}

#[test]
fn the_endpoint_is_served_everywhere_only_when_every_app_node_listens_on_its_port() {
    let table = PrimaryEndpointTable::new();
    // A control plane that runs no apps and no workers: nothing is missing.
    assert!(table.served_everywhere(&[], 6040));

    // Worker 7 has not read the endpoints: it does not serve them (an older
    // agent, Docker in a VM, or still starting).
    assert!(!table.served_everywhere(&[7], 6040));
    table.worker_serves(7, [6040]);
    assert!(table.served_everywhere(&[7], 6040));
    assert!(!table.served_everywhere(&[7, 8], 6040));
    // A cluster the worker was not told about yet, or whose port another
    // process holds there: not listened on, so not served.
    assert!(!table.served_everywhere(&[7], 6050));

    // The control plane runs apps: only once its own forwarder listens on
    // the port.
    let slot = NodeEndpointSlot::new();
    table.serve_control_plane(slot.clone());
    assert!(!table.served_everywhere(&[7], 6040), "still starting");
    slot.publish(EndpointState::Served("172.18.0.1".parse().unwrap()));
    assert!(!table.served_everywhere(&[7], 6040), "not listening yet");
    slot.set_listening([6040]);
    assert!(table.served_everywhere(&[7], 6040));
    slot.publish(EndpointState::NotServed);
    assert!(!table.served_everywhere(&[7], 6040), "Docker in a VM");
}

#[test]
fn the_wire_form_of_the_workers_view_round_trips() {
    let table = PrimaryEndpointTable::new();
    table.expect(5);
    table.mark_loaded();
    let json = serde_json::to_string(&table.workers()).unwrap();
    assert_eq!(
        serde_json::from_str::<WorkerEndpoints>(&json).unwrap(),
        table.workers()
    );
}

#[test]
fn the_wire_form_round_trips_and_tolerates_a_missing_upstream() {
    let parsed: Vec<PrimaryEndpoint> =
        serde_json::from_str(r#"[{"service_id":4,"listen_port":6050}]"#).unwrap();
    assert_eq!(parsed, vec![endpoint_with(4, 6050, None)]);
    let full = endpoint_with(
        4,
        6050,
        Some(Upstream {
            member: "m".into(),
            host: "10.0.0.3".into(),
            port: 6051,
        }),
    );
    let json = serde_json::to_string(&full).unwrap();
    assert_eq!(
        serde_json::from_str::<PrimaryEndpoint>(&json).unwrap(),
        full
    );
}

fn endpoint_with(service_id: i32, listen_port: u16, upstream: Option<Upstream>) -> PrimaryEndpoint {
    PrimaryEndpoint {
        service_id,
        listen_port,
        upstream,
    }
}

#[test]
fn a_local_gateway_is_listened_on() {
    assert_eq!(
        check_listen_address("apps", loopback()).unwrap(),
        loopback()
    );
}

#[test]
fn a_gateway_inside_a_docker_vm_is_not_served() {
    // TEST-NET-1 is never assigned to this host, like a Docker Desktop or
    // Colima network gateway, which lives inside the VM.
    let vm_gateway: IpAddr = "192.0.2.1".parse().unwrap();
    let error = check_listen_address("apps", vm_gateway).unwrap_err();
    assert!(
        matches!(error, PrimaryEndpointError::GatewayNotLocal { gateway, .. } if gateway == vm_gateway),
        "{error}"
    );
    assert!(error.to_string().contains("192.0.2.1"), "{error}");
}

#[tokio::test]
async fn the_hosts_entry_names_the_endpoint_host() {
    assert_eq!(
        extra_host("172.18.0.1".parse().unwrap()),
        "temps-node.internal:172.18.0.1"
    );
    assert_eq!(
        extra_host("fd00::1".parse().unwrap()),
        "temps-node.internal:[fd00::1]"
    );
    let slot = NodeEndpointSlot::new();
    slot.publish(EndpointState::Served("172.18.0.1".parse().unwrap()));
    assert_eq!(
        slot.extra_host().await.as_deref(),
        Some("temps-node.internal:172.18.0.1")
    );
    slot.publish(EndpointState::NotServed);
    assert_eq!(slot.extra_host().await, None);
}

#[tokio::test]
async fn a_container_created_while_the_node_starts_waits_for_the_endpoint() {
    let slot = NodeEndpointSlot::new();
    let publisher = slot.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        publisher.publish(EndpointState::Served("172.18.0.1".parse().unwrap()));
    });
    assert_eq!(
        slot.extra_host().await.as_deref(),
        Some("temps-node.internal:172.18.0.1"),
        "a container created before the gateway is known still gets the name"
    );
}

#[tokio::test(start_paused = true)]
async fn a_node_that_never_settles_gives_no_entry_after_the_wait() {
    let slot = NodeEndpointSlot::new();
    assert_eq!(slot.settled(SLOT_SETTLE_WAIT).await, EndpointState::Pending);
    assert_eq!(slot.extra_host().await, None);
}
