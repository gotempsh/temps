// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The standby resolver answers while the agent is down (`standby` module).
//!
//! Each test plays both processes in one: an "agent" resolver and its
//! [`StandbyLink`], and a standby serving its control socket. Taking the
//! agent down is what the kernel does when the agent process exits: its DNS
//! sockets close and its end of the control connection closes. A fake
//! upstream records every name forwarded to it, so a test can tell a name
//! answered from the zone from one that left the node.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use hickory_proto::op::{Message, MessageType, OpCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{RData, Record, RecordType};
use temps_node_dns::resolve::{parse_test_query_name, resolve_over_udp, ResolveAnswer};
use temps_node_dns::standby::{
    bind_control_socket, build_identity, lock_control_socket, serve, StandbyError, StandbyLauncher,
    StandbyLink, StandbyLinkTimings, StandbyTimings, CONTROL_SOCKET_NAME,
};
use temps_node_dns::{DnsPolicySlot, ResolverConfig, ResolverHandle, ResolverLiveness, ZoneRecord};
use temps_workload::{WorkloadKind, WorkloadRef};
use temps_workload_netpol::dns::NamedWorkload;
use temps_workload_netpol::{
    Action, Direction, DnsPolicy, IdentityMap, L4Protocol, Origin, Peer, PortRange, Profile, Rule,
    WorkloadPolicy,
};
use tokio::net::UdpSocket;

const INTERNAL_NAME: &str = "db.shop.temps.local";
const INTERNAL_IP: &str = "10.237.1.10";
const PUBLIC_ANSWER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

/// A public DNS server stand-in: answers every A query with
/// [`PUBLIC_ANSWER`] and records the names it was asked.
async fn fake_upstream() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let mut buffer = vec![0u8; 4096];
        loop {
            let Ok((received, peer)) = socket.recv_from(&mut buffer).await else {
                return;
            };
            let Ok(query) = Message::from_vec(&buffer[..received]) else {
                continue;
            };
            let Some(question) = query.queries.first().cloned() else {
                continue;
            };
            log.lock()
                .unwrap()
                .push(question.name().to_ascii().to_ascii_lowercase());
            let mut response =
                Message::new(query.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_desired = query.metadata.recursion_desired;
            response.metadata.recursion_available = true;
            response.add_query(question.clone());
            if question.query_type() == RecordType::A {
                response.add_answer(Record::from_rdata(
                    question.name().clone(),
                    60,
                    RData::A(A(PUBLIC_ANSWER)),
                ));
            }
            let _ = socket.send_to(&response.to_vec().unwrap(), peer).await;
        }
    });
    (address, seen)
}

/// A loopback port free for both UDP and TCP right now (the resolver binds
/// both). Tests run in parallel, so a port only checked for UDP can be held
/// over TCP by another test's connection.
fn free_address() -> SocketAddr {
    loop {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = tcp.local_addr().unwrap();
        if std::net::UdpSocket::bind(address).is_ok() {
            return address;
        }
    }
}

/// The agent's resolver: fed locally, listening on `listen`, forwarding to
/// `upstream`, persisting its zone in `dir` like a worker does.
fn agent_config(listen: SocketAddr, dir: &Path, upstream: SocketAddr) -> ResolverConfig {
    let mut config = ResolverConfig::new_local_feed(0, listen.ip(), dir.to_path_buf());
    config.listen_addrs = vec![listen];
    config.upstream_resolvers = vec![upstream];
    config.share_address = true;
    config
}

async fn start_agent_resolver(
    config: ResolverConfig,
    policy: DnsPolicySlot,
    records: bool,
) -> ResolverHandle {
    let handle = ResolverHandle::start_with_policy(config, Some(policy))
        .await
        .expect("agent resolver starts");
    if records {
        // Persisted to zone.json, as every applied generation is.
        handle.zone.replace(
            1,
            vec![ZoneRecord {
                id: 10,
                fqdn: INTERNAL_NAME.into(),
                record_type: "A".into(),
                target_ip: Some(INTERNAL_IP.into()),
                target_port: None,
                ttl: 5,
                owner_kind: "service".into(),
                owner_id: 10,
                node_id: None,
                generation: 1,
            }],
        );
    }
    handle
}

/// A launcher for a standby that is already running: never called.
struct AlreadyRunning;

#[async_trait::async_trait]
impl StandbyLauncher for AlreadyRunning {
    async fn launch(&self, socket: &Path) -> Result<(), StandbyError> {
        Err(StandbyError::Launch {
            program: "none".into(),
            source: Box::new(std::io::Error::other(format!(
                "the test runs its own standby on {}",
                socket.display()
            ))),
        })
    }
}

/// A launcher that starts the standby in this process, as `temps agent
/// dns-standby` would in its own.
struct InProcess {
    launches: Mutex<u32>,
}

#[async_trait::async_trait]
impl StandbyLauncher for InProcess {
    async fn launch(&self, socket: &Path) -> Result<(), StandbyError> {
        *self.launches.lock().unwrap() += 1;
        spawn_standby(socket);
        Ok(())
    }
}

fn spawn_standby(socket: &Path) -> tokio::task::JoinHandle<Result<(), StandbyError>> {
    let listener = bind_control_socket(socket).expect("bind the control socket");
    let path = socket.to_path_buf();
    tokio::spawn(serve(listener, path, fast_standby()))
}

fn fast_standby() -> StandbyTimings {
    StandbyTimings {
        retry: Duration::from_millis(50),
        unarmed_exit: Duration::from_secs(60),
    }
}

fn fast_link() -> StandbyLinkTimings {
    StandbyLinkTimings {
        policy_check: Duration::from_millis(50),
        reply_timeout: Duration::from_secs(2),
        launch_wait: Duration::from_secs(2),
        initial_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        placeholder_grace: Duration::ZERO,
    }
}

async fn query(server: SocketAddr, name: &str) -> Result<ResolveAnswer, String> {
    resolve_over_udp(server, parse_test_query_name(name).unwrap(), RecordType::A)
        .await
        .map_err(|error| error.to_string())
}

/// Query until `server` answers (the standby binds within its retry
/// interval of the agent going away).
async fn query_until_answered(server: SocketAddr, name: &str) -> ResolveAnswer {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match query(server, name).await {
            Ok(answer) => return answer,
            Err(error) if tokio::time::Instant::now() >= deadline => {
                panic!("{name} was never answered on {server}: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

fn answer_ips(answer: &ResolveAnswer) -> Vec<String> {
    answer
        .answers
        .iter()
        .filter(|record| record.record_type == "A")
        .map(|record| record.data.clone())
        .collect()
}

fn open_policy() -> DnsPolicySlot {
    Arc::new(ArcSwap::from_pointee(DnsPolicy::open()))
}

/// 127.0.0.1, where the test asks from, as a restricted sandbox linked to
/// the service owning [`INTERNAL_NAME`].
fn restricted_localhost() -> DnsPolicy {
    let sandbox = WorkloadRef::new(WorkloadKind::Sandbox, 1);
    let db = WorkloadRef::new(WorkloadKind::Service, 10);
    let policy = WorkloadPolicy {
        subject: sandbox,
        egress: Profile::Restricted,
        ingress: Profile::Open,
        rules: vec![Rule {
            id: 1,
            direction: Direction::Egress,
            peer: Peer::Workload(db),
            ports: Some(PortRange::single(5432)),
            protocol: L4Protocol::Tcp,
            action: Action::Allow,
            origin: Origin::Link,
        }],
    };
    let identities = IdentityMap::new().with(sandbox, IpAddr::V4(Ipv4Addr::LOCALHOST));
    DnsPolicy::build(
        &[policy],
        &identities,
        &[NamedWorkload {
            fqdn: INTERNAL_NAME.into(),
            owner: db,
        }],
        &[],
    )
}

fn socket_in(dir: &Path) -> PathBuf {
    dir.join(CONTROL_SOCKET_NAME)
}

#[tokio::test]
async fn dns_keeps_answering_while_the_agent_is_down_and_hands_back() {
    let dir = tempfile::tempdir().unwrap();
    let (upstream, forwarded) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let standby = spawn_standby(&socket);

    // The agent runs: its resolver answers and its link arms the standby.
    let policy = open_policy();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy.clone(),
        fast_link(),
    );
    link.arm(agent.standby_config(), agent.liveness());
    link.wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("the standby is armed");

    // The agent goes down: its sockets and its control connection close.
    agent.shutdown().await;
    drop(link);

    let internal = query_until_answered(listen, INTERNAL_NAME).await;
    assert_eq!(internal.rcode, "NOERROR");
    assert!(internal.authoritative, "answered from the zone snapshot");
    assert_eq!(answer_ips(&internal), vec![INTERNAL_IP.to_string()]);

    let public = query(listen, "example.com")
        .await
        .expect("a public name resolves");
    assert_eq!(public.rcode, "NOERROR");
    assert_eq!(answer_ips(&public), vec![PUBLIC_ANSWER.to_string()]);

    let unknown = query(listen, "missing.shop.temps.local")
        .await
        .expect("an unknown internal name is answered");
    assert_eq!(unknown.rcode, "NXDOMAIN");

    {
        let seen = forwarded.lock().unwrap();
        assert!(
            seen.iter().any(|name| name.starts_with("example.com")),
            "the public name was forwarded: {seen:?}"
        );
        assert!(
            !seen.iter().any(|name| name.contains("temps.local")),
            "no temps.local name ever reaches an upstream: {seen:?}"
        );
    }

    // The agent comes back: it binds next to the standby, then arms it,
    // which makes the standby stop answering.
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        false,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy.clone(),
        fast_link(),
    );
    // A liveness this test controls: below, the resolver is shut down with
    // the link held to show the standby stood down, which the real one
    // would (rightly) report as a dead resolver.
    link.arm(agent.standby_config(), ResolverLiveness::manual());
    link.wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("the standby is armed again");
    let back = query(listen, INTERNAL_NAME)
        .await
        .expect("the agent answers");
    assert_eq!(answer_ips(&back), vec![INTERNAL_IP.to_string()]);

    // The standby really let go: with the agent's resolver gone but its
    // link still connected (agent alive), nothing answers.
    agent.shutdown().await;
    let unanswered = query(listen, INTERNAL_NAME).await;
    assert!(
        unanswered.is_err(),
        "the standby stopped answering once armed: {unanswered:?}"
    );

    link.retire();
    let exited = tokio::time::timeout(Duration::from_secs(5), standby)
        .await
        .expect("the standby exits when retired")
        .unwrap();
    assert!(exited.is_ok(), "{exited:?}");
    assert!(!socket.exists(), "its socket file is removed");
}

#[tokio::test]
async fn the_standby_answers_when_the_agents_resolver_dies_but_the_agent_lives() {
    // The agent process stays up and keeps its link (no reconcile runs: its
    // control plane is unreachable), but its resolver's tasks stop.
    let dir = tempfile::tempdir().unwrap();
    let (upstream, _) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let standby = spawn_standby(&socket);

    let policy = open_policy();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy,
        fast_link(),
    );
    link.arm(agent.standby_config(), agent.liveness());
    link.wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("armed");

    agent.shutdown().await;
    link.wait_for(Duration::from_secs(5), |state| !state.armed)
        .await
        .expect("the link lets go of a dead resolver on its own");
    let internal = query_until_answered(listen, INTERNAL_NAME).await;
    assert_eq!(answer_ips(&internal), vec![INTERNAL_IP.to_string()]);

    drop(link);
    standby.abort();
}

#[tokio::test]
async fn a_restricted_workload_stays_restricted_while_the_standby_answers() {
    let dir = tempfile::tempdir().unwrap();
    let (upstream, forwarded) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let standby = spawn_standby(&socket);

    let policy = open_policy();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy.clone(),
        fast_link(),
    );
    link.arm(agent.standby_config(), agent.liveness());
    let open = link
        .wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("armed with the open policy");

    // The enforcer restricts this source; the link passes the new policy
    // on without being asked, and the standby confirms that arm too.
    policy.store(Arc::new(restricted_localhost()));
    link.wait_for(Duration::from_secs(5), |state| {
        state.armed && state.arms > open.arms
    })
    .await
    .expect("the standby confirmed the restricted policy");

    agent.shutdown().await;
    drop(link);

    let allowed = query_until_answered(listen, INTERNAL_NAME).await;
    assert_eq!(
        answer_ips(&allowed),
        vec![INTERNAL_IP.to_string()],
        "the linked service still resolves"
    );
    let external = query(listen, "example.com")
        .await
        .expect("a refused name is answered");
    assert_eq!(external.rcode, "NXDOMAIN", "no external lookups");
    assert!(
        forwarded.lock().unwrap().is_empty(),
        "nothing a restricted source asks leaves the node: {:?}",
        forwarded.lock().unwrap()
    );

    standby.abort();
}

#[tokio::test]
async fn the_agent_starts_a_standby_when_none_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (upstream, _) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let launcher = Arc::new(InProcess {
        launches: Mutex::new(0),
    });

    let policy = open_policy();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(socket.clone(), launcher.clone(), policy, fast_link());
    assert!(
        !link.state().armed,
        "nothing happens before the agent arms it"
    );
    link.arm(agent.standby_config(), agent.liveness());
    link.wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("a launched standby is armed");
    assert_eq!(*launcher.launches.lock().unwrap(), 1);

    agent.shutdown().await;
    drop(link);
    let internal = query_until_answered(listen, INTERNAL_NAME).await;
    assert_eq!(answer_ips(&internal), vec![INTERNAL_IP.to_string()]);
}

#[tokio::test]
async fn a_second_standby_refuses_to_replace_a_live_one() {
    let dir = tempfile::tempdir().unwrap();
    let socket = socket_in(dir.path());
    let first = spawn_standby(&socket);
    let second = bind_control_socket(&socket);
    assert!(
        matches!(second, Err(StandbyError::AlreadyRunning { .. })),
        "{second:?}"
    );
    first.abort();
}

/// A restarted agent's policy slot holds a placeholder until its enforcer's
/// first pass. The link arms the standby without a policy meanwhile: it
/// stands down at once (it no longer serves the zone it loaded when the
/// previous agent went down) but keeps the restrictions that agent sent,
/// and takes the enforcer's first snapshot when it comes.
#[tokio::test]
async fn a_restarted_agent_stands_the_standby_down_but_keeps_its_restrictions() {
    let dir = tempfile::tempdir().unwrap();
    let (upstream, forwarded) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let standby = spawn_standby(&socket);

    // The previous agent restricted this source, then went down.
    let previous_policy: DnsPolicySlot = Arc::new(ArcSwap::from_pointee(restricted_localhost()));
    let previous = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        previous_policy.clone(),
        true,
    )
    .await;
    let previous_link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        previous_policy,
        fast_link(),
    );
    previous_link.arm(previous.standby_config(), previous.liveness());
    previous_link
        .wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("armed with the restriction");
    previous.shutdown().await;
    drop(previous_link);
    query_until_answered(listen, INTERNAL_NAME).await;

    // The restarted agent: nothing enforced yet.
    let policy = temps_node_dns::open_dns_policy_slot();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy.clone(),
        StandbyLinkTimings {
            placeholder_grace: Duration::from_secs(60),
            ..fast_link()
        },
    );
    link.arm(agent.standby_config(), agent.liveness());
    let stood_down = link
        .wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("the standby stands down before any policy pass");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        link.state().arms,
        stood_down.arms,
        "the placeholder is not sent again on every check"
    );

    // The agent goes down again before its enforcer ran: the standby
    // answers with the restriction it kept.
    agent.shutdown().await;
    drop(link);
    query_until_answered(listen, INTERNAL_NAME).await;
    let external = query(listen, "example.com")
        .await
        .expect("a refused name is answered");
    assert_eq!(external.rcode, "NXDOMAIN", "still no external lookups");
    assert!(
        forwarded.lock().unwrap().is_empty(),
        "the restriction survived the restart: {:?}",
        forwarded.lock().unwrap()
    );

    // Once the enforcer stores a snapshot, even one that finds the node
    // open, the standby takes it.
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy.clone(),
        StandbyLinkTimings {
            placeholder_grace: Duration::from_secs(60),
            ..fast_link()
        },
    );
    link.arm(agent.standby_config(), agent.liveness());
    let kept = link
        .wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("stood down");
    policy.store(Arc::new(DnsPolicy::open()));
    link.wait_for(Duration::from_secs(5), |state| {
        state.armed && state.arms > kept.arms
    })
    .await
    .expect("armed with the enforcer's snapshot");
    agent.shutdown().await;
    drop(link);
    query_until_answered(listen, INTERNAL_NAME).await;
    query(listen, "example.com")
        .await
        .expect("an external name is answered");
    assert!(
        !forwarded.lock().unwrap().is_empty(),
        "the open snapshot replaced the restriction"
    );

    standby.abort();
}

/// The agent hands DNS back only on its own resolver's answer: the standby
/// answers the readiness probe too (any Temps resolver serves the address),
/// but never passes for the agent's.
#[tokio::test]
async fn the_agents_probe_does_not_take_the_standby_for_its_resolver() {
    use temps_node_dns::probe::{probe_agent_resolver, probe_resolver};
    let dir = tempfile::tempdir().unwrap();
    let (upstream, _) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let standby = spawn_standby(&socket);
    let policy = open_policy();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        policy.clone(),
        fast_link(),
    );
    link.arm(agent.standby_config(), agent.liveness());
    link.wait_for(Duration::from_secs(5), |state| state.armed)
        .await
        .expect("armed");
    assert!(probe_agent_resolver(listen).await, "the agent answers");

    // The agent goes down; the standby answers in its place.
    agent.shutdown().await;
    drop(link);
    query_until_answered(listen, INTERNAL_NAME).await;
    assert!(probe_resolver(listen).await, "a Temps resolver answers");
    assert!(
        !probe_agent_resolver(listen).await,
        "the standby's answer is not the agent's"
    );

    standby.abort();
}

#[tokio::test]
async fn one_standby_at_a_time_owns_the_control_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = socket_in(dir.path());
    let first = lock_control_socket(&socket, Duration::ZERO).expect("the first lock");
    // A second standby started at the same time waits, then gives up
    // without touching the socket.
    let second = lock_control_socket(&socket, Duration::from_millis(100));
    assert!(
        matches!(second, Err(StandbyError::AlreadyRunning { .. })),
        "{second:?}"
    );
    // Once the first exits, the next one takes over.
    drop(first);
    lock_control_socket(&socket, Duration::ZERO).expect("the lock is free again");
}

/// A stand-in standby that says it runs `build` and confirms every arm. It
/// ignores the first `ignore_exits` exit requests (as a stuck standby does)
/// and counts every exit it receives.
/// A standby that answers `hello` as `build` and confirms every arm. It
/// ignores the first `ignore_exits` exits (stuck, holding the connection),
/// and with `drop_first_armed` closes the first connection it confirmed an
/// arm on, as if that connection broke, while it keeps running.
fn spawn_fake_standby(
    socket: &Path,
    build: &'static str,
    ignore_exits: usize,
    drop_first_armed: bool,
) -> (tokio::task::JoinHandle<()>, Arc<Mutex<usize>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_util::codec::{Framed, LinesCodec};
    let listener = bind_control_socket(socket).expect("bind the control socket");
    let exits = Arc::new(Mutex::new(0usize));
    let seen = exits.clone();
    let path = socket.to_path_buf();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        let mut drop_next_armed = drop_first_armed;
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut framed = Framed::new(stream, LinesCodec::new());
            let hello = format!(
                r#"{{"type":"hello","protocol":1,"build":"{build}","pid":1,"serving":false}}"#
            );
            if framed.send(hello).await.is_err() {
                continue;
            }
            while let Some(Ok(line)) = framed.next().await {
                if line.contains(r#""type":"arm""#) {
                    let _ = framed.send(r#"{"type":"armed"}"#.to_string()).await;
                    if drop_next_armed {
                        drop_next_armed = false;
                        break;
                    }
                } else if line.contains(r#""type":"exit""#) {
                    let count = {
                        let mut exits = seen.lock().unwrap();
                        *exits += 1;
                        *exits
                    };
                    if count > ignore_exits {
                        let _ = std::fs::remove_file(&path);
                        return;
                    }
                    // Stuck: neither exits nor closes the connection.
                    held.push(framed);
                    break;
                }
            }
        }
    });
    (task, exits)
}

#[tokio::test]
async fn turning_cluster_dns_off_retries_until_the_standby_exits() {
    let dir = tempfile::tempdir().unwrap();
    let socket = socket_in(dir.path());
    let (fake, exits) = spawn_fake_standby(&socket, "any-build", 1, false);
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        open_policy(),
        StandbyLinkTimings {
            reply_timeout: Duration::from_millis(200),
            ..fast_link()
        },
    );
    link.retire();
    // The first exit is never confirmed; the link asks again on its own,
    // without another `retire`.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while *exits.lock().unwrap() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the link stopped asking the standby to exit"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::timeout(Duration::from_secs(5), fake)
        .await
        .expect("the standby exits on the second request")
        .unwrap();
}

/// The control plane can make the server private long after the resolver and
/// its standby started: the standby is armed again, so it does not ask the
/// public servers either when it takes over.
#[tokio::test]
async fn the_standby_is_armed_again_when_the_server_becomes_private() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_util::codec::{Framed, LinesCodec};

    let dir = tempfile::tempdir().unwrap();
    let socket = socket_in(dir.path());
    let listener = bind_control_socket(&socket).expect("bind the control socket");
    let (arms, mut armed_as) = tokio::sync::mpsc::channel(8);
    let hello = format!(
        r#"{{"type":"hello","protocol":1,"build":"{}","pid":1,"serving":false}}"#,
        build_identity()
    );
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut framed = Framed::new(stream, LinesCodec::new());
        framed.send(hello).await.unwrap();
        while let Some(Ok(line)) = framed.next().await {
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            framed.send(r#"{"type":"armed"}"#).await.unwrap();
            let _ = arms
                .send(message["config"]["private_server"].as_bool())
                .await;
        }
    });

    let _open = temps_core::outbound::testing::private_server(false);
    let (upstream, _) = fake_upstream().await;
    let config = agent_config(free_address(), dir.path(), upstream);
    let agent = start_agent_resolver(config, open_policy(), false).await;
    let link = StandbyLink::start_with(
        socket.clone(),
        Arc::new(AlreadyRunning),
        open_policy(),
        fast_link(),
    );
    link.arm(agent.standby_config(), agent.liveness());
    let next = Duration::from_secs(5);
    let first = tokio::time::timeout(next, armed_as.recv()).await.unwrap();
    assert_eq!(first, Some(Some(false)));

    let _private = temps_core::outbound::testing::private_server(true);
    let again = tokio::time::timeout(next, armed_as.recv())
        .await
        .expect("the standby is armed again");
    assert_eq!(again, Some(Some(true)));
}

/// After an upgrade replaced the executable and before the agent restarts,
/// a standby the link starts runs the new build. The agent keeps it rather
/// than replacing it over and over with the same file.
#[tokio::test]
async fn a_standby_the_link_started_from_a_newer_build_is_kept() {
    struct NewerBuild {
        launches: Mutex<u32>,
        exits: Mutex<Option<Arc<Mutex<usize>>>>,
    }

    #[async_trait::async_trait]
    impl StandbyLauncher for NewerBuild {
        async fn launch(&self, socket: &Path) -> Result<(), StandbyError> {
            *self.launches.lock().unwrap() += 1;
            // Its first connection breaks after the arm: the link has to
            // reach it again, and must keep it then too.
            let (_, exits) = spawn_fake_standby(socket, "9.9.9+upgraded", usize::MAX, true);
            *self.exits.lock().unwrap() = Some(exits);
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let (upstream, _) = fake_upstream().await;
    let listen = free_address();
    let socket = socket_in(dir.path());
    let policy = open_policy();
    let agent = start_agent_resolver(
        agent_config(listen, dir.path(), upstream),
        policy.clone(),
        true,
    )
    .await;
    let launcher = Arc::new(NewerBuild {
        launches: Mutex::new(0),
        exits: Mutex::new(None),
    });
    let link = StandbyLink::start_with(socket.clone(), launcher.clone(), policy, fast_link());
    link.arm(agent.standby_config(), agent.liveness());
    let state = link
        .wait_for(Duration::from_secs(5), |state| {
            state.armed && state.arms >= 2
        })
        .await
        .expect("the newer standby is armed again after reconnecting");
    assert_eq!(state.last_error, None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *launcher.launches.lock().unwrap(),
        1,
        "started once, then kept across the reconnect"
    );
    let exits = launcher.exits.lock().unwrap().clone().expect("launched");
    assert_eq!(*exits.lock().unwrap(), 0, "never told to exit");
    assert!(link.state().armed);
    agent.shutdown().await;
}

#[tokio::test]
async fn a_standby_nobody_arms_exits_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let socket = socket_in(dir.path());
    let listener = bind_control_socket(&socket).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        serve(
            listener,
            socket.clone(),
            StandbyTimings {
                retry: Duration::from_millis(50),
                unarmed_exit: Duration::from_millis(200),
            },
        ),
    )
    .await
    .expect("an idle standby exits");
    assert!(result.is_ok(), "{result:?}");
    assert!(!socket.exists());
}
