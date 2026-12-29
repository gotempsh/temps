// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;

use super::*;

struct FakeUrl(Mutex<Result<(String, bool), String>>);

impl FakeUrl {
    fn set(&self, base: &str, configured: bool) {
        *self.0.lock().unwrap() = Ok((base.to_string(), configured));
    }
}

#[async_trait]
impl ApiAddressSource for FakeUrl {
    async fn address(&self) -> Result<WorkloadApiAddress, String> {
        let (base, configured) = self.0.lock().unwrap().clone()?;
        Ok(WorkloadApiAddress::from_base_url(&base, configured))
    }
}

struct FakeVantage {
    answer: Mutex<ContainerConnect>,
    tried: Mutex<Vec<Vec<SocketAddr>>>,
    docker_host: Mutex<Option<IpAddr>>,
}

impl FakeVantage {
    fn set(&self, answer: ContainerConnect) {
        *self.answer.lock().unwrap() = answer;
    }
}

#[async_trait]
impl ContainerVantage for FakeVantage {
    async fn running_container(&self) -> Option<String> {
        match &*self.answer.lock().unwrap() {
            ContainerConnect::NoContainer => None,
            ContainerConnect::Connected { container }
            | ContainerConnect::Failed { container, .. }
            | ContainerConnect::Unverified { container, .. } => Some(container.clone()),
        }
    }

    async fn docker_host(&self) -> Option<IpAddr> {
        *self.docker_host.lock().unwrap()
    }

    async fn connect(&self, targets: &[SocketAddr], _timeout: Duration) -> ContainerConnect {
        self.tried.lock().unwrap().push(targets.to_vec());
        self.answer.lock().unwrap().clone()
    }
}

struct FakeLookup(Mutex<Result<Vec<SocketAddr>, String>>);

#[async_trait]
impl HostLookup for FakeLookup {
    async fn lookup(&self, _host: &str, _port: u16) -> Result<Vec<SocketAddr>, String> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct FakeAlarm {
    open: Mutex<Option<OpenReachAlarm>>,
    raised: Mutex<Vec<(String, String, serde_json::Value)>>,
    cleared: Mutex<u32>,
}

#[async_trait]
impl ReachAlarm for FakeAlarm {
    async fn open(&self) -> Result<Option<OpenReachAlarm>, AlarmError> {
        Ok(self.open.lock().unwrap().clone())
    }

    async fn raise(
        &self,
        cause: &str,
        message: String,
        detail: serde_json::Value,
    ) -> Result<(), AlarmError> {
        let api_url = detail["api_url"].as_str().map(str::to_string);
        let error = detail["error"].as_str().map(str::to_string);
        let id = {
            let mut raised = self.raised.lock().unwrap();
            raised.push((cause.to_string(), message, detail));
            raised.len() as i32 + 6
        };
        *self.open.lock().unwrap() = Some(OpenReachAlarm {
            id,
            cause: Some(cause.to_string()),
            api_url,
            error,
            fired_at: Utc::now(),
        });
        Ok(())
    }

    async fn clear(&self) -> Result<(), AlarmError> {
        *self.cleared.lock().unwrap() += 1;
        *self.open.lock().unwrap() = None;
        Ok(())
    }
}

struct Fixture {
    url: Arc<FakeUrl>,
    vantage: Arc<FakeVantage>,
    lookup: Arc<FakeLookup>,
    alarm: Arc<FakeAlarm>,
    reach: ControlPlaneReach,
}

fn target() -> SocketAddr {
    "203.0.113.10:443".parse().unwrap()
}

fn running(container: &str) -> ContainerConnect {
    ContainerConnect::Connected {
        container: container.to_string(),
    }
}

fn refused(container: &str) -> ContainerConnect {
    ContainerConnect::Failed {
        container: container.to_string(),
        error: "203.0.113.10:443: connection refused".to_string(),
    }
}

fn fixture(base: &str, configured: bool, answer: ContainerConnect) -> Fixture {
    let url = Arc::new(FakeUrl(Mutex::new(Ok((base.to_string(), configured)))));
    let vantage = Arc::new(FakeVantage {
        answer: Mutex::new(answer),
        tried: Mutex::new(Vec::new()),
        docker_host: Mutex::new(Some("172.17.0.1".parse().unwrap())),
    });
    let lookup = Arc::new(FakeLookup(Mutex::new(Ok(vec![target()]))));
    let alarm = Arc::new(FakeAlarm::default());
    let reach = ControlPlaneReach::new(url.clone(), vantage.clone(), lookup.clone(), alarm.clone());
    Fixture {
        url,
        vantage,
        lookup,
        alarm,
        reach,
    }
}

const GOOD: &str = "https://temps.example.com";

#[tokio::test]
async fn before_the_first_pass_a_usable_address_is_unknown() {
    let f = fixture(GOOD, true, ContainerConnect::NoContainer);
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.api_url, "https://temps.example.com/api");
    assert_eq!(status.state, ControlPlaneReachState::Unknown);
    assert!(
        status.reason.starts_with("Not checked yet."),
        "{}",
        status.reason
    );
    assert!(
        status.reason.contains("temps.example.com:443"),
        "{}",
        status.reason
    );
    assert_eq!(status.fix, None);
    assert_eq!(status.setup_path, None);
    assert_eq!(status.checked_at, None);
}

#[tokio::test]
async fn an_unset_address_is_reported_without_an_alarm_until_something_runs() {
    let f = fixture("http://localho.st", false, ContainerConnect::NoContainer);

    // Reported before any pass, so setup can say so.
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::NotReachable);
    assert_eq!(status.cause, Some(ControlPlaneReachCause::Address));
    assert!(
        status.reason.contains("No external URL is set"),
        "{}",
        status.reason
    );
    assert_eq!(status.setup_path.as_deref(), Some("/settings"));
    assert!(status.fix.is_some());
    assert_eq!(status.alarm_id, None);

    assert!(f.reach.check_once().await, "an unusable address is failing");
    assert!(
        f.alarm.raised.lock().unwrap().is_empty(),
        "nobody is affected yet"
    );
    assert!(
        f.vantage.tried.lock().unwrap().is_empty(),
        "no connection is tried"
    );

    // The first deployment makes it an alarm, raised once.
    f.vantage.set(running("shop-1"));
    assert!(f.reach.check_once().await);
    assert!(f.reach.check_once().await);
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 1, "{raised:?}");
    let (cause, message, detail) = &raised[0];
    assert_eq!(cause, "address");
    assert!(message.contains("No external URL is set"), "{message}");
    assert!(
        message.contains("Set the external URL under Settings"),
        "{message}"
    );
    assert_eq!(detail["api_url"], "http://localho.st/api");
    assert_eq!(detail["container"], "shop-1");

    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::NotReachable);
    assert_eq!(status.alarm_id, Some(7));
    assert!(status.since.is_some());
}

#[tokio::test]
async fn correcting_the_address_ends_its_alarm_even_when_nothing_can_be_probed() {
    let f = fixture("http://localhost:8080", true, running("shop-1"));
    assert!(f.reach.check_once().await);
    assert_eq!(f.alarm.raised.lock().unwrap().len(), 1);

    f.url.set(GOOD, true);
    // The status reflects the new address at once, before the next pass.
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::Unknown);
    assert_eq!(status.alarm_id, None);

    f.vantage.set(ContainerConnect::Unverified {
        container: "shop-1".to_string(),
        reason: "Operation not permitted".to_string(),
    });
    assert!(!f.reach.check_once().await);
    assert_eq!(*f.alarm.cleared.lock().unwrap(), 1);

    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::Unknown);
    assert!(
        status.reason.contains("Operation not permitted"),
        "{}",
        status.reason
    );
    assert!(!status.reason.contains("shop-1"), "{}", status.reason);
}

#[tokio::test]
async fn an_alarm_about_the_old_address_gives_way_to_what_is_wrong_now() {
    let f = fixture("http://localhost:8080", true, running("shop-1"));
    assert!(f.reach.check_once().await);
    assert_eq!(f.alarm.raised.lock().unwrap().len(), 1);

    // The address is corrected, but its port is closed to containers.
    f.url.set(GOOD, true);
    f.vantage.set(refused("shop-1"));
    assert!(f.reach.check_once().await);
    assert_eq!(
        *f.alarm.cleared.lock().unwrap(),
        1,
        "the alarm about localhost is over"
    );
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.cause, Some(ControlPlaneReachCause::Connection));
    assert_eq!(
        status.alarm_id, None,
        "one failed connection is not an alarm yet"
    );

    assert!(f.reach.check_once().await);
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 2, "{raised:?}");
    assert_eq!(raised[1].0, "connection");
    assert_eq!(raised[1].2["api_url"], "https://temps.example.com/api");
    assert!(!raised[1].1.contains("localhost"), "{}", raised[1].1);
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.alarm_id, Some(8));

    // Breaking the address again replaces the connection alarm in turn.
    f.url.set("http://127.0.0.1:8080", true);
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.cause, Some(ControlPlaneReachCause::Address));
    assert_eq!(
        status.alarm_id, None,
        "the open alarm is about another address"
    );
    assert!(f.reach.check_once().await);
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 3, "{raised:?}");
    assert_eq!(raised[2].0, "address");
    assert_eq!(raised[2].2["api_url"], "http://127.0.0.1:8080/api");
    assert_eq!(f.reach.status().await.unwrap().alarm_id, Some(9));
}

#[tokio::test]
async fn a_password_in_the_external_url_reaches_neither_the_status_nor_the_alarm() {
    let f = fixture(
        "http://admin:s3cret@localhost:8080",
        true,
        running("shop-1"),
    );
    assert!(f.reach.check_once().await);

    let status = f.reach.status().await.unwrap();
    assert_eq!(status.api_url, "http://localhost:8080/api");
    assert!(!status.reason.contains("s3cret"), "{}", status.reason);
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert!(!raised[0].1.contains("s3cret"), "{}", raised[0].1);
    assert!(
        !raised[0].2.to_string().contains("s3cret"),
        "{}",
        raised[0].2
    );
}

#[tokio::test]
async fn one_failed_connection_is_not_an_alarm_and_two_in_a_row_are() {
    let f = fixture(GOOD, true, refused("shop-1"));

    assert!(f.reach.check_once().await);
    assert!(f.alarm.raised.lock().unwrap().is_empty());
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::NotReachable);
    assert_eq!(status.cause, Some(ControlPlaneReachCause::Connection));
    assert_eq!(status.alarm_id, None);
    assert!(
        status.reason.contains("connection refused"),
        "{}",
        status.reason
    );
    assert!(
        status.reason.contains("inside a running container"),
        "{}",
        status.reason
    );
    assert!(
        !status.reason.contains("shop-1"),
        "the status never names a container: {}",
        status.reason
    );
    assert!(status.checked_at.is_some());
    assert!(
        status
            .fix
            .as_deref()
            .unwrap()
            .contains("temps.example.com:443"),
        "{:?}",
        status.fix
    );

    assert!(f.reach.check_once().await);
    assert!(f.reach.check_once().await);
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].0, "connection");
    assert!(
        raised[0].1.contains("inside container shop-1"),
        "{}",
        raised[0].1
    );
    assert_eq!(raised[0].2["container"], "shop-1");
    assert_eq!(raised[0].2["error"], "203.0.113.10:443: connection refused");
    assert_eq!(f.reach.status().await.unwrap().alarm_id, Some(7));
}

#[tokio::test]
async fn a_failure_of_the_previous_address_does_not_count_against_a_new_one() {
    let f = fixture(GOOD, true, refused("shop-1"));
    assert!(f.reach.check_once().await);

    f.url.set("https://other.example.com", true);
    assert!(f.reach.check_once().await);
    assert!(
        f.alarm.raised.lock().unwrap().is_empty(),
        "the new address has failed once"
    );

    assert!(f.reach.check_once().await);
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].2["api_url"], "https://other.example.com/api");
}

#[tokio::test]
async fn a_success_between_failures_starts_the_count_again() {
    let f = fixture(GOOD, true, refused("shop-1"));
    assert!(f.reach.check_once().await);
    f.vantage.set(running("shop-1"));
    assert!(!f.reach.check_once().await);
    f.vantage.set(refused("shop-1"));
    assert!(f.reach.check_once().await);
    assert!(f.alarm.raised.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_connection_that_opens_clears_the_alarm() {
    let f = fixture(GOOD, true, refused("shop-1"));
    f.reach.check_once().await;
    f.reach.check_once().await;
    assert_eq!(f.alarm.raised.lock().unwrap().len(), 1);

    f.vantage.set(running("shop-2"));
    assert!(!f.reach.check_once().await);
    assert_eq!(*f.alarm.cleared.lock().unwrap(), 1);

    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::Reachable);
    assert_eq!(status.cause, None);
    assert_eq!(
        status.reason,
        "A connection from inside a running container to temps.example.com:443 opened."
    );
    assert!(status.checked_at.is_some());
    assert_eq!(status.fix, None);
    assert_eq!(status.alarm_id, None);
}

#[tokio::test]
async fn a_connection_alarm_stays_open_while_nothing_can_be_tried() {
    let f = fixture(GOOD, true, refused("shop-1"));
    f.reach.check_once().await;
    f.reach.check_once().await;

    f.vantage.set(ContainerConnect::NoContainer);
    assert!(!f.reach.check_once().await);
    assert_eq!(*f.alarm.cleared.lock().unwrap(), 0);
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::Unknown);
    assert!(
        status.reason.contains("no deployed container is running"),
        "{}",
        status.reason
    );
}

#[tokio::test]
async fn a_name_that_does_not_resolve_counts_as_a_failed_connection() {
    let f = fixture(GOOD, true, running("shop-1"));
    *f.lookup.0.lock().unwrap() = Err("no such host".to_string());

    assert!(f.reach.check_once().await);
    assert!(f.reach.check_once().await);
    assert!(f.vantage.tried.lock().unwrap().is_empty());
    let raised = f.alarm.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(
        raised[0].2["error"],
        "temps.example.com does not resolve: no such host"
    );
}

/// What a new instance gives its apps until an external URL is set.
const DOCKER_HOST: &str = "http://host.docker.internal:3000";

#[tokio::test]
async fn the_name_docker_gives_containers_is_tried_where_they_find_it() {
    let f = fixture(DOCKER_HOST, true, running("shop-1"));
    // This machine does not know the name, and is not asked.
    *f.lookup.0.lock().unwrap() = Err("no such host".to_string());

    assert!(!f.reach.check_once().await);
    assert_eq!(
        *f.vantage.tried.lock().unwrap(),
        vec![vec!["172.17.0.1:3000".parse::<SocketAddr>().unwrap()]]
    );
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::Reachable);

    // A refused connection to it still counts.
    f.vantage.set(refused("shop-1"));
    assert!(f.reach.check_once().await);
    assert!(f.reach.check_once().await);
    assert_eq!(f.alarm.raised.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_address_docker_does_not_tell_is_unknown_not_an_alarm() {
    let f = fixture(DOCKER_HOST, true, running("shop-1"));
    *f.lookup.0.lock().unwrap() = Err("no such host".to_string());
    *f.vantage.docker_host.lock().unwrap() = None;

    for _ in 0..3 {
        assert!(!f.reach.check_once().await);
    }
    assert!(f.alarm.raised.lock().unwrap().is_empty());
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::Unknown);
}

#[tokio::test]
async fn an_alarm_raised_because_this_machine_does_not_know_the_name_is_withdrawn() {
    let unverified = || ContainerConnect::Unverified {
        container: "shop-1".to_string(),
        reason: "not Linux".to_string(),
    };
    let alarm = |error: &str| OpenReachAlarm {
        id: 1,
        cause: Some(CAUSE_CONNECTION.to_string()),
        api_url: Some(format!("{DOCKER_HOST}/api")),
        error: Some(error.to_string()),
        fired_at: Utc::now(),
    };
    let f = fixture(DOCKER_HOST, true, unverified());
    *f.alarm.open.lock().unwrap() =
        Some(alarm("host.docker.internal does not resolve: no such host"));
    f.reach.check_once().await;
    assert_eq!(*f.alarm.cleared.lock().unwrap(), 1);

    // One about a connection that was really refused stays.
    let f = fixture(DOCKER_HOST, true, unverified());
    *f.alarm.open.lock().unwrap() = Some(alarm("172.17.0.1:3000: connection refused"));
    f.reach.check_once().await;
    assert_eq!(*f.alarm.cleared.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_failure_with_nothing_running_raises_no_alarm() {
    let f = fixture(GOOD, true, ContainerConnect::NoContainer);
    *f.lookup.0.lock().unwrap() = Ok(Vec::new());
    for _ in 0..3 {
        assert!(f.reach.check_once().await);
    }
    assert!(f.alarm.raised.lock().unwrap().is_empty());
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.state, ControlPlaneReachState::NotReachable);
    assert!(
        status.reason.contains("resolves to no address"),
        "{}",
        status.reason
    );
    assert!(
        status.reason.contains("will not arrive"),
        "{}",
        status.reason
    );
}

#[tokio::test]
async fn at_most_the_first_few_addresses_of_a_name_are_tried() {
    let f = fixture(GOOD, true, running("shop-1"));
    let many: Vec<SocketAddr> = (1..=9)
        .map(|n| format!("203.0.113.{n}:443").parse().unwrap())
        .collect();
    *f.lookup.0.lock().unwrap() = Ok(many.clone());
    f.reach.check_once().await;
    let tried = f.vantage.tried.lock().unwrap().clone();
    assert_eq!(tried, vec![many[..MAX_TARGETS].to_vec()]);
}

#[tokio::test]
async fn an_answer_about_another_address_is_not_reported_for_the_current_one() {
    let f = fixture(GOOD, true, running("shop-1"));
    f.reach.check_once().await;
    assert_eq!(
        f.reach.status().await.unwrap().state,
        ControlPlaneReachState::Reachable
    );

    f.url.set("https://other.example.com", true);
    let status = f.reach.status().await.unwrap();
    assert_eq!(status.api_url, "https://other.example.com/api");
    assert_eq!(status.state, ControlPlaneReachState::Unknown);
    assert!(
        status.reason.starts_with("Not checked yet."),
        "{}",
        status.reason
    );
}

#[tokio::test]
async fn unreadable_settings_fail_the_status_and_skip_the_pass() {
    let f = fixture(GOOD, true, running("shop-1"));
    *f.url.0.lock().unwrap() = Err("connection closed".to_string());
    assert!(!f.reach.check_once().await);
    assert!(f.alarm.raised.lock().unwrap().is_empty());
    let error = f.reach.status().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Could not read the external URL of this Temps instance: connection closed"
    );
}
