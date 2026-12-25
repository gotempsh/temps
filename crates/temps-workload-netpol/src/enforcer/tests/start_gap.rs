// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A container has no usable time between its start and its policy.

use super::*;

const SUBNET: &str = "10.237.1.0/24";

fn workload_network() -> ObservedNetwork {
    ObservedNetwork {
        name: "temps".into(),
        subnets: vec![SUBNET.parse().unwrap()],
        reserved: Vec::new(),
        bridge: Some("br-work".into()),
        temps_owned: false,
    }
}

fn enforcing() -> Harness {
    let h = harness(NodeMode::Enforce);
    h.instances
        .networks
        .lock()
        .unwrap()
        .push(workload_network());
    h
}

fn start(h: &Harness, container: ObservedContainer) {
    h.instances.containers.lock().unwrap().push(container);
}

fn stop(h: &Harness, id: &str) {
    h.instances
        .containers
        .lock()
        .unwrap()
        .retain(|c| c.id != id);
}

fn sandbox_container(id: u32, owner: &str, ip: &str) -> ObservedContainer {
    container(
        id,
        &[(labels::KIND, "sandbox"), (labels::OWNER_ID, owner)],
        ip,
    )
}

/// The addresses the ruleset in force lets through.
async fn known(h: &Harness) -> Vec<String> {
    let applied = h.executor.applied.lock().await;
    let ruleset = applied.last().expect("a ruleset is in force");
    let set = ruleset
        .split_once("set known_v4 {")
        .unwrap_or_else(|| panic!("nothing is held: {ruleset}"))
        .1;
    let elements = set.split_once('}').unwrap().0;
    elements
        .split_once('{')
        .map(|(_, list)| list.split(',').map(|a| a.trim().to_string()).collect())
        .unwrap_or_default()
}

async fn forgotten(h: &Harness) -> Vec<Vec<String>> {
    h.executor
        .forgotten
        .lock()
        .await
        .iter()
        .map(|(addresses, _)| addresses.iter().map(ToString::to_string).collect())
        .collect()
}

#[tokio::test]
async fn an_enforcing_node_holds_every_address_no_pass_has_seen() {
    let mut h = enforcing();
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(known(&h).await, ["10.237.1.2", "10.237.1.3", "10.237.1.4"]);
    let ruleset = h.executor.applied.lock().await.last().unwrap().clone();
    assert!(ruleset.contains("ip saddr @held_subnets_v4 ip saddr != @known_v4 counter drop"));

    // A container Temps does not manage is let through by the next pass.
    start(&h, container(9, &[], "10.237.1.9"));
    h.enforcer.reconcile().await.unwrap();
    assert!(known(&h).await.contains(&"10.237.1.9".to_string()));

    // One that is gone frees its address: the next holder is held again.
    stop(&h, "c9");
    h.enforcer.reconcile().await.unwrap();
    assert!(!known(&h).await.contains(&"10.237.1.9".to_string()));
}

/// The network new workloads join is held before the first one is on it, and
/// a network nothing of Temps is on is left alone.
#[tokio::test]
async fn only_workload_networks_are_held() {
    let mut h = harness(NodeMode::Enforce);
    h.instances.containers.lock().unwrap().clear();
    h.instances.networks.lock().unwrap().extend([
        workload_network(),
        ObservedNetwork {
            name: "operators-own".into(),
            subnets: vec!["10.99.0.0/16".parse().unwrap()],
            ..workload_network()
        },
        ObservedNetwork {
            name: "sandbox-net".into(),
            subnets: vec!["10.98.0.0/16".parse().unwrap()],
            temps_owned: true,
            ..workload_network()
        },
    ]);
    h.enforcer = h.enforcer.with_workload_network("temps");
    h.enforcer.reconcile().await.unwrap();
    let applied = h.executor.applied.lock().await;
    let ruleset = applied.last().unwrap();
    assert!(
        ruleset.contains("elements = { 10.98.0.0/16, 10.237.1.0/24 }"),
        "{ruleset}"
    );
    assert!(!ruleset.contains("10.99."), "{ruleset}");
}

/// Observing blocks nothing and cuts nothing.
#[tokio::test]
async fn off_and_shadow_hold_nothing() {
    for mode in [NodeMode::Off, NodeMode::Shadow] {
        let mut h = enforcing();
        h.policies.set_mode(mode);
        h.enforcer.reconcile().await.unwrap();
        let applied = h.executor.applied.lock().await;
        let host_ports = h.executor.host_ports.lock().await;
        for ruleset in applied.iter().chain(host_ports.iter()) {
            assert!(
                !ruleset.contains('{'),
                "{mode}: only leftovers are removed: {ruleset}"
            );
        }
        assert!(forgotten(&h).await.is_empty(), "{mode}");
    }
}

/// Connections opened before the rules applied are dropped once, only for the
/// workloads the rules restrict, and never the ones the host opened.
#[tokio::test]
async fn connections_older_than_the_rules_are_forgotten_once() {
    let mut h = enforcing();
    h.policies.set_snapshot(PolicySnapshot {
        system_ingress: vec!["10.20.1.4/32".parse().unwrap()],
        ..harness_snapshot()
    });
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(forgotten(&h).await, [["10.237.1.2"]], "only the sandbox");
    assert!(
        h.executor.forgotten.lock().await[0]
            .1
            .contains(&"10.20.1.4/32".parse().unwrap()),
        "another node's proxy keeps its connections"
    );
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(forgotten(&h).await.len(), 1, "not on every pass");

    // It restarts on an address an open workload had before.
    stop(&h, "c1");
    stop(&h, "c3");
    start(&h, sandbox_container(5, "1", "10.237.1.4"));
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(forgotten(&h).await[1..], [["10.237.1.4"]]);
}

/// A workload that runs without rules may have opened anything. Its first
/// ones judge that, though its address is an old acquaintance.
#[tokio::test]
async fn the_first_rules_of_a_running_workload_judge_its_connections() {
    let mut h = enforcing();
    let restricted = harness_snapshot();
    h.policies.set_snapshot(PolicySnapshot {
        policies: Vec::new(),
        ..harness_snapshot()
    });
    h.enforcer.reconcile().await.unwrap();
    assert!(forgotten(&h).await.is_empty(), "nothing is restricted");
    h.policies.set_snapshot(restricted);
    h.enforcer.reconcile().await.unwrap();
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(forgotten(&h).await, [["10.237.1.2"]], "once");
}

/// Only the host-port table is removed by something else. The policy's own
/// table still lists every address, which says nothing about what they
/// opened through the host meanwhile.
#[tokio::test]
async fn a_partly_removed_ruleset_judges_connections_again() {
    let mut h = enforcing();
    h.enforcer.reconcile().await.unwrap();
    let policy = h.executor.applied.lock().await.last().unwrap().clone();
    *h.executor.listing.lock().await = Some(policy);
    let removed = {
        let mut kernel = h.executor.kernel.lock().await;
        let before = kernel.len();
        kernel.retain(|table| !table.contains("temps_netpol_t_hp"));
        before - kernel.len()
    };
    assert_eq!(removed, 1);
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(forgotten(&h).await, [["10.237.1.2"], ["10.237.1.2"]]);
}

/// Temps's own proxy for restricted workloads is replaced while the policy
/// cannot be read: the policy in force names it, so it is let through.
#[tokio::test]
async fn a_replaced_system_container_is_not_held_by_an_outage() {
    let mut h = enforcing();
    let away = Arc::new(std::sync::atomic::AtomicBool::new(false));
    h.enforcer.policies = Arc::new(Unreachable {
        inner: h.policies.clone(),
        away: away.clone(),
        snapshot_only: false,
    });
    h.policies.set_snapshot(PolicySnapshot {
        system_containers: vec![SystemContainer {
            name_prefix: "temps-proxy-".into(),
            ports: None,
            protocol: L4Protocol::Tcp,
        }],
        ..harness_snapshot()
    });
    h.enforcer.reconcile().await.unwrap();
    away.store(true, Ordering::Relaxed);
    start(
        &h,
        ObservedContainer {
            name: "temps-proxy-2".into(),
            ..container(15, &[], "10.237.1.25")
        },
    );
    start(&h, container(16, &[], "10.237.1.26"));
    h.enforcer.reconcile().await.unwrap();
    let known = known(&h).await;
    assert!(known.contains(&"10.237.1.25".to_string()), "{known:?}");
    assert!(!known.contains(&"10.237.1.26".to_string()), "{known:?}");
}

#[tokio::test]
async fn forgetting_connections_is_retried_until_it_works() {
    let mut h = enforcing();
    h.executor.fail_forget.store(true, Ordering::Relaxed);
    assert!(
        matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ),
        "the rules are in force either way"
    );
    h.executor.fail_forget.store(false, Ordering::Relaxed);
    assert!(matches!(
        h.enforcer.reconcile().await.unwrap(),
        PassOutcome::Unchanged { .. }
    ));
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(forgotten(&h).await, [["10.237.1.2"], ["10.237.1.2"]]);
}

/// Restarting Temps cuts no connection of a workload the rules already
/// covered; an address they did not cover is treated as new.
#[tokio::test]
async fn a_restarted_process_forgets_nothing_the_old_rules_covered() {
    for (address, expected) in [("10.237.1.2", 0), ("10.237.1.77", 1)] {
        let mut h = enforcing();
        *h.executor.listing.lock().await = Some(format!(
            "table inet temps_netpol_t {{\n\tset known_v4 {{\n\t\ttype ipv4_addr\n\t\telements = {{ {address} }}\n\t}}\n}}\n"
        ));
        h.enforcer.reconcile().await.unwrap();
        assert_eq!(forgotten(&h).await.len(), expected, "{address}");
    }
}

/// A source that cannot be reached after its first answer.
struct Unreachable {
    inner: Arc<StaticPolicySource>,
    away: Arc<std::sync::atomic::AtomicBool>,
    /// Only the snapshot fails; the mode is still read.
    snapshot_only: bool,
}

impl Unreachable {
    fn answer(&self, mode: bool) -> Result<(), EnforcerError> {
        if self.away.load(Ordering::Relaxed) && !(mode && self.snapshot_only) {
            return Err(EnforcerError::Source {
                node: "node-a".into(),
                reason: "unreachable".into(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl PolicySource for Unreachable {
    async fn mode(&self) -> Result<NodeMode, EnforcerError> {
        self.answer(true)?;
        self.inner.mode().await
    }
    async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
        self.answer(false)?;
        self.inner.snapshot().await
    }
}

/// While the control plane is away a workload that restarts keeps its
/// network and its rules; one the held policy cannot judge stays held.
#[tokio::test]
async fn an_unreadable_policy_neither_strands_nor_frees_a_container() {
    follow_containers_while_away(false).await;
}

/// Node 0 reads its mode and its policy with separate queries.
#[tokio::test]
async fn an_unreadable_snapshot_neither_strands_nor_frees_a_container() {
    follow_containers_while_away(true).await;
}

/// A node that only computes has no policy in force to go on with.
#[tokio::test]
async fn an_unreadable_snapshot_fails_a_pass_that_does_not_enforce() {
    let mut h = enforcing();
    let away = Arc::new(std::sync::atomic::AtomicBool::new(false));
    h.enforcer.policies = Arc::new(Unreachable {
        inner: h.policies.clone(),
        away: away.clone(),
        snapshot_only: true,
    });
    h.enforcer.reconcile().await.unwrap();
    h.policies.set_mode(NodeMode::Shadow);
    away.store(true, Ordering::Relaxed);
    assert!(h.enforcer.reconcile().await.is_err());
}

/// The rules vanish while the control plane is away, and putting them back
/// fails once: the next pass tries again instead of waiting for a policy.
#[tokio::test]
async fn a_failed_repair_is_retried_while_the_policy_cannot_be_read() {
    for snapshot_only in [false, true] {
        let mut h = enforcing();
        let away = Arc::new(std::sync::atomic::AtomicBool::new(false));
        h.enforcer.policies = Arc::new(Unreachable {
            inner: h.policies.clone(),
            away: away.clone(),
            snapshot_only,
        });
        // Nothing but having been let through speaks for this one.
        start(&h, container(14, &[], "10.237.1.24"));
        h.enforcer.reconcile().await.unwrap();
        let before = known(&h).await;
        assert!(before.contains(&"10.237.1.24".to_string()));
        let forgotten_before = forgotten(&h).await.len();
        away.store(true, Ordering::Relaxed);
        h.executor.kernel.lock().await.clear();
        h.executor.fail_next.store(true, Ordering::Relaxed);
        assert!(matches!(
            h.enforcer.reconcile().await,
            Err(EnforcerError::Apply { .. })
        ));
        assert!(matches!(
            h.enforcer.reconcile().await.unwrap(),
            PassOutcome::Applied(_)
        ));
        assert_eq!(known(&h).await, before, "everyone it let through before");
        assert_eq!(
            forgotten(&h).await[forgotten_before..],
            [["10.237.1.2"]],
            "what was opened without rules is judged again"
        );
    }
}

/// A node told to stop enforcing does not start again on its own because
/// removing the rules failed and the next pass could not read the mode.
#[tokio::test]
async fn a_node_told_to_stop_enforcing_never_goes_back_to_the_held_policy() {
    for mode in [NodeMode::Off, NodeMode::Shadow] {
        let mut h = enforcing();
        let away = Arc::new(std::sync::atomic::AtomicBool::new(false));
        h.enforcer.policies = Arc::new(Unreachable {
            inner: h.policies.clone(),
            away: away.clone(),
            snapshot_only: false,
        });
        h.enforcer.reconcile().await.unwrap();
        h.policies.set_mode(mode);
        h.executor.fail_next.store(true, Ordering::Relaxed);
        h.enforcer.reconcile().await.unwrap_err();
        away.store(true, Ordering::Relaxed);
        assert!(
            matches!(
                h.enforcer.reconcile().await,
                Err(EnforcerError::Source { .. })
            ),
            "{mode:?}"
        );
    }
}

async fn follow_containers_while_away(snapshot_only: bool) {
    let mut h = enforcing();
    let away = Arc::new(std::sync::atomic::AtomicBool::new(true));
    h.enforcer.policies = Arc::new(Unreachable {
        inner: h.policies.clone(),
        away: away.clone(),
        snapshot_only,
    });
    assert!(
        h.enforcer.reconcile().await.is_err(),
        "nothing was ever read, so there is nothing to go on with"
    );
    away.store(false, Ordering::Relaxed);
    h.enforcer.reconcile().await.unwrap();
    away.store(true, Ordering::Relaxed);

    // The restricted sandbox and the open deployment restart elsewhere.
    stop(&h, "c1");
    stop(&h, "c3");
    start(&h, sandbox_container(11, "1", "10.237.1.21"));
    start(
        &h,
        container(12, &[(ENVIRONMENT_LABEL, "7")], "10.237.1.22"),
    );
    // A sandbox and a container the held policy has never heard of.
    start(&h, sandbox_container(13, "99", "10.237.1.23"));
    start(&h, container(14, &[], "10.237.1.24"));
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(
        known(&h).await,
        ["10.237.1.3", "10.237.1.21", "10.237.1.22"]
    );
    {
        let applied = h.executor.applied.lock().await;
        let ruleset = applied.last().unwrap();
        assert!(
            set_elements(ruleset, "w_sandbox_1_v4").contains("10.237.1.21"),
            "it keeps its rules: {ruleset}"
        );
    }

    away.store(false, Ordering::Relaxed);
    h.enforcer.reconcile().await.unwrap();
    assert_eq!(known(&h).await.len(), 5, "everyone, once it answers");

    // Leaving enforce drops what was held on to.
    h.policies.set_mode(NodeMode::Off);
    h.enforcer.reconcile().await.unwrap();
    if snapshot_only {
        h.policies.set_mode(NodeMode::Enforce);
    }
    away.store(true, Ordering::Relaxed);
    assert!(h.enforcer.reconcile().await.is_err());
}

/// The receiver's published port is closed on the host; one of a workload
/// without ingress rules is not.
#[tokio::test]
async fn published_ports_of_restricted_receivers_are_closed_to_workloads() {
    let mut h = enforcing();
    let publish = |port| PublishedPort {
        address: "0.0.0.0".parse().unwrap(),
        port,
        udp: false,
    };
    for c in h.instances.containers.lock().unwrap().iter_mut() {
        match c.id.as_str() {
            "c2" => c.published.push(publish(15432)),
            "c3" => c.published.push(publish(18080)),
            _ => {}
        }
    }
    let mut snapshot = harness_snapshot();
    snapshot.policies.push(WorkloadPolicy {
        subject: service(5),
        egress: Profile::Open,
        ingress: Profile::Restricted,
        rules: Vec::new(),
    });
    h.policies.set_snapshot(snapshot);
    h.enforcer.reconcile().await.unwrap();
    let host_ports = h.executor.host_ports.lock().await;
    let ruleset = host_ports.last().unwrap();
    assert!(
        ruleset.contains(
            "ct direction original ip saddr @port_sources_v4 tcp dport { 15432 } counter reject"
        ),
        "{ruleset}"
    );
    assert!(ruleset.contains(SUBNET), "{ruleset}");
    assert!(!ruleset.contains("18080"), "{ruleset}");
}

/// A container start is a pass within the debounce with nftables too, and
/// only while enforcing: elsewhere it would be a query for nothing.
#[tokio::test(start_paused = true)]
async fn a_container_start_wakes_an_enforcing_node_only() {
    for (mode, woken) in [(NodeMode::Enforce, 1), (NodeMode::Off, 0)] {
        let h = enforcing();
        h.policies.set_mode(mode);
        let wake = Arc::new(tokio::sync::Notify::new());
        let modes = Arc::new(AtomicUsize::new(0));
        struct Counting(Arc<StaticPolicySource>, Arc<AtomicUsize>);
        #[async_trait]
        impl PolicySource for Counting {
            async fn mode(&self) -> Result<NodeMode, EnforcerError> {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.mode().await
            }
            async fn snapshot(&self) -> Result<PolicySnapshot, EnforcerError> {
                self.0.snapshot().await
            }
        }
        let mut enforcer = h.enforcer.with_wake(wake.clone());
        enforcer.policies = Arc::new(Counting(h.policies.clone(), modes.clone()));
        let run = tokio::spawn(enforcer.run(Duration::from_secs(15)));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(modes.load(Ordering::Relaxed), 1, "{mode}: the first pass");
        wake.notify_one();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(modes.load(Ordering::Relaxed), 1 + woken, "{mode}");
        run.abort();
    }
}
