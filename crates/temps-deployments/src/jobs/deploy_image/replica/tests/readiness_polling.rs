// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How often a starting replica is polled: soon enough that a deployment does
//! not sit out a fixed pause after its application is up, rarely enough not to
//! flood the application, Docker or the deployment log.

use super::*;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

/// An application under test: what each request is answered with, in order
/// (the last answer repeats), and when it starts listening and dies.
struct App {
    port: u16,
    requests: Arc<AtomicUsize>,
}

struct AppScript {
    listens_after: Duration,
    answers: &'static [&'static str],
    dies_after_first_answer: Option<Duration>,
}

impl Default for AppScript {
    fn default() -> Self {
        Self {
            listens_after: Duration::ZERO,
            answers: &["200 OK"],
            dies_after_first_answer: None,
        }
    }
}

impl App {
    async fn start(script: AppScript) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let port = closed_port().await;
        let requests = Arc::new(AtomicUsize::new(0));
        let served = requests.clone();
        let bind = move || tokio::net::TcpListener::bind(("127.0.0.1", port));
        // Already listening when this returns, unless the script says later.
        let listening = match script.listens_after {
            Duration::ZERO => Some(bind().await.unwrap()),
            _ => None,
        };
        tokio::spawn(async move {
            let listener = match listening {
                Some(listener) => listener,
                None => {
                    tokio::time::sleep(script.listens_after).await;
                    bind().await.unwrap()
                }
            };
            let mut dies_at = None;
            loop {
                let accepted = match dies_at {
                    Some(at) => match tokio::time::timeout_at(at, listener.accept()).await {
                        Ok(accepted) => accepted,
                        Err(_) => return,
                    },
                    None => listener.accept().await,
                };
                let Ok((mut stream, _)) = accepted else {
                    return;
                };
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).await;
                let index = served.fetch_add(1, Ordering::SeqCst);
                let status = script.answers[index.min(script.answers.len() - 1)];
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
                if let (None, Some(after)) = (dies_at, script.dies_after_first_answer) {
                    dies_at = Some(tokio::time::Instant::now() + after);
                }
            }
        });
        Self { port, requests }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

fn running_with_restarts(restarts: i64) -> Result<ContainerInfo, String> {
    Ok(ContainerInfo {
        status: DeployerContainerStatus::Running,
        restart_count: Some(restarts),
        ..Default::default()
    })
}

struct Outcome {
    result: Result<(String, u16, Option<u16>), WorkflowError>,
    elapsed: Duration,
    lines: Vec<String>,
    deployer: Arc<ScriptedDeployer>,
}

impl Outcome {
    fn failure(&self) -> String {
        match &self.result {
            Err(WorkflowError::JobExecutionFailed(message)) => message.clone(),
            other => panic!("expected JobExecutionFailed, got {other:?}"),
        }
    }

    fn lines_with(&self, needle: &str) -> usize {
        self.lines
            .iter()
            .filter(|line| line.contains(needle))
            .count()
    }
}

/// Deploys an HTTP-probed replica on `port` within `limit_secs`, its
/// inspections after the first two (bind check, wait-for-running) scripted.
async fn deploy_probed(
    port: u16,
    inspections: Vec<Result<ContainerInfo, String>>,
    limit_secs: u64,
) -> Outcome {
    let (deployer, mut job) = http_probed(port, inspections);
    job.config.health_check_timeout_secs = limit_secs;
    let writer = Arc::new(RecordingLogWriter::default());
    let context = context_writing_to(&writer);
    let started = Instant::now();
    let result = deploy(&job, &context, &deployer, &remote_on("127.0.0.1"), false).await;
    let elapsed = started.elapsed();
    let lines = writer.lines.lock().unwrap().clone();
    Outcome {
        result,
        elapsed,
        lines,
        deployer,
    }
}

/// The reported delay: the first probe lands before any real application
/// listens, and a fixed pause after it used to hold the deployment for 5 s.
#[tokio::test]
async fn an_app_listening_just_after_the_first_probe_is_ready_without_a_long_pause() {
    let app = App::start(AppScript {
        listens_after: Duration::from_millis(600),
        ..Default::default()
    })
    .await;

    let outcome = deploy_probed(app.port, Vec::new(), 30).await;

    outcome.result.expect("the app is healthy");
    assert!(
        outcome.elapsed < Duration::from_secs(6),
        "listening after 0.6 s and confirmed 2 s later, it took {:?}",
        outcome.elapsed
    );
    assert_eq!(app.requests(), 2, "ready means two probes, no fewer");
}

/// A refused connection costs the application nothing, so its probes do not
/// back off the way those of an unhealthy application do.
#[tokio::test]
async fn an_app_that_takes_seconds_to_listen_is_still_noticed_at_once() {
    let app = App::start(AppScript {
        listens_after: Duration::from_millis(3_600),
        ..Default::default()
    })
    .await;

    let outcome = deploy_probed(app.port, Vec::new(), 30).await;

    outcome.result.expect("the app is healthy");
    assert!(
        outcome.elapsed < Duration::from_secs(8),
        "backing off would have looked again at 7.5 s, it took {:?}",
        outcome.elapsed
    );
}

#[tokio::test]
async fn a_container_docker_starts_late_is_noticed_without_a_long_pause() {
    for not_running in [
        state(DeployerContainerStatus::Created),
        Err("agent is busy".to_string()),
    ] {
        let deployer = Arc::new(ScriptedDeployer::inspecting([
            not_running.clone(),
            not_running,
            state(DeployerContainerStatus::Running),
        ]));
        let mut job = builder().build(deployer.clone()).unwrap();
        job.config.health_check_timeout_secs = 30;
        let writer = Arc::new(RecordingLogWriter::default());
        let context = context_writing_to(&writer);
        let started = Instant::now();

        deploy(&job, &context, &deployer, &NodeAssignment::Local, false)
            .await
            .expect("it runs in the end");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let lines = writer.lines.lock().unwrap();
        let waiting = lines
            .iter()
            .filter(|line| line.contains("waiting...") || line.contains("status check failed"))
            .count();
        assert_eq!(waiting, 1, "polling faster must not log faster: {lines:?}");
    }
}

/// Probing a closed port often is free for the application, but the
/// inspections and log lines that came with each probe are not.
#[tokio::test]
async fn an_app_that_never_listens_keeps_its_deadline_inspections_and_log_short() {
    let outcome = deploy_probed(closed_port().await, Vec::new(), 3).await;

    let message = outcome.failure();
    assert!(
        message.contains("never accepted connections on port 3000")
            && message.contains("limit of 3s"),
        "{message}"
    );
    assert!(
        outcome.elapsed >= Duration::from_secs(3) && outcome.elapsed < Duration::from_secs(15),
        "{:?}",
        outcome.elapsed
    );
    assert_eq!(outcome.lines_with("Connectivity check failed"), 1);
    assert_eq!(
        outcome.deployer.inspected(),
        3,
        "bind check, wait-for-running, and one before the first probe"
    );
}

/// The gap between the two healthy probes is what keeps an application that
/// answers and then exits from replacing the deployment that still works.
#[tokio::test]
async fn an_app_that_answers_once_and_then_dies_is_not_ready() {
    let app = App::start(AppScript {
        dies_after_first_answer: Some(Duration::from_secs(1)),
        ..Default::default()
    })
    .await;

    let outcome = deploy_probed(app.port, Vec::new(), 4).await;

    let message = outcome.failure();
    assert!(message.contains("health checks did not pass"), "{message}");
    assert_eq!(app.requests(), 1);
}

#[tokio::test]
async fn an_exit_between_the_two_healthy_probes_fails_at_once() {
    let app = App::start(AppScript::default()).await;

    let outcome = deploy_probed(
        app.port,
        vec![
            running_with_restarts(0),
            Ok(ContainerInfo {
                status: DeployerContainerStatus::Exited,
                exit_code: Some(1),
                restart_count: Some(0),
                ..Default::default()
            }),
        ],
        30,
    )
    .await;

    let message = outcome.failure();
    assert!(
        message.starts_with("Container exited during startup"),
        "{message}"
    );
    assert!(
        outcome.elapsed < Duration::from_secs(15),
        "{:?}",
        outcome.elapsed
    );
}

/// Faster probes meet a crash-looping application in more of its short
/// lives, so two answers only count when one process gave both.
#[tokio::test]
async fn healthy_probes_of_two_different_processes_do_not_make_a_replica_ready() {
    let app = App::start(AppScript::default()).await;

    let outcome = deploy_probed(
        app.port,
        vec![
            running_with_restarts(0),
            running_with_restarts(1),
            running_with_restarts(1),
        ],
        30,
    )
    .await;

    outcome
        .result
        .expect("the restarted process passes both probes");
    assert_eq!(app.requests(), 3);
}

/// A warming application answers every probe, and each one counts against
/// its rate limiter and lands in its access log.
#[tokio::test]
async fn an_app_that_answers_unhealthy_is_probed_less_and_less() {
    let app = App::start(AppScript {
        answers: &["503 Service Unavailable"],
        ..Default::default()
    })
    .await;

    let outcome = deploy_probed(app.port, Vec::new(), 5).await;

    let message = outcome.failure();
    assert!(message.contains("HTTP 503"), "{message}");
    assert!(
        (2..=4).contains(&app.requests()),
        "at 0, 0.5, 1.5 and 3.5 s: {}",
        app.requests()
    );
    assert_eq!(outcome.lines_with("Health check failed"), 1);
}

/// Following a redirect costs the application requests too, and the error it
/// ends in must not pass for an application that is not listening yet.
#[tokio::test]
async fn a_probe_path_that_redirects_nowhere_is_probed_less_and_less() {
    for (redirect, requests_per_probe) in [
        ("302 Found\r\nLocation: /ready", 11),
        ("302 Found\r\nLocation: http://127.0.0.1:1/", 1),
    ] {
        let answers: &'static [&'static str] = Box::leak(Box::new([redirect]));
        let app = App::start(AppScript {
            answers,
            ..Default::default()
        })
        .await;

        let outcome = deploy_probed(app.port, Vec::new(), 5).await;

        outcome.failure();
        assert!(
            (1..=4 * requests_per_probe).contains(&app.requests()),
            "{redirect}: {} requests, expected probes at 0, 0.5, 1.5 and 3.5 s",
            app.requests()
        );
    }
}

/// The last probe gets what is left of the startup timeout. Running out of
/// that says nothing new, and the port hint must survive it.
#[tokio::test]
async fn a_last_probe_cut_short_keeps_the_reason_found_before_it() {
    // Connections queue up here and are never answered.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = temps_core::http_client::client_builder().build().unwrap();
    let probe = |port: u16, budget: Duration| {
        client
            .get(format!("http://127.0.0.1:{port}/ready"))
            .timeout(budget)
            .send()
    };
    let full = Duration::from_secs(5);
    let refused = probe(closed_port().await, full).await.unwrap_err();
    let silent_port = silent.local_addr().unwrap().port();
    let unanswered = probe(silent_port, Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(refused.is_connect() && unanswered.is_timeout());

    let message_after = |last_budget| {
        let mut probe = ReadinessProbeState::default();
        probe.record_transport_error(&refused, full);
        probe.record_transport_error(&unanswered, last_budget);
        probe.timeout_message(3000, "/ready", 30, 30)
    };

    let cut_short = message_after(Duration::from_millis(40));
    assert!(
        cut_short.contains("never accepted connections on port 3000"),
        "{cut_short}"
    );
    let too_slow = message_after(full);
    assert!(too_slow.contains("no response within 5s"), "{too_slow}");
}

#[tokio::test]
async fn an_app_that_starts_answering_with_an_error_is_reported_at_once() {
    let app = App::start(AppScript {
        listens_after: Duration::from_secs(3),
        answers: &["503 Service Unavailable"],
        ..Default::default()
    })
    .await;

    let outcome = deploy_probed(app.port, Vec::new(), 6).await;

    outcome.failure();
    assert_eq!(outcome.lines_with("Connectivity check failed"), 1);
    assert_eq!(outcome.lines_with("error status 503"), 1);
}

#[tokio::test]
async fn an_app_that_finishes_warming_up_is_ready_soon_after() {
    let app = App::start(AppScript {
        answers: &["503 Service Unavailable", "200 OK"],
        ..Default::default()
    })
    .await;

    let outcome = deploy_probed(app.port, Vec::new(), 30).await;

    outcome.result.expect("the app recovered");
    assert!(
        outcome.elapsed < Duration::from_secs(6),
        "{:?}",
        outcome.elapsed
    );
}

/// Polls sent in `window` when each one after the first waits `pause(n,
/// elapsed)` and the poll itself takes no time: the most there can be.
fn polls_within(window: Duration, pause: impl Fn(u32, Duration) -> Duration) -> u32 {
    let (mut polls, mut elapsed) = (1, Duration::ZERO);
    loop {
        elapsed += pause(polls, elapsed);
        if elapsed >= window {
            return polls;
        }
        polls += 1;
    }
}

#[test]
fn the_probe_rate_is_bounded() {
    let refused = |_, elapsed| poll_interval(elapsed);
    assert_eq!(polls_within(Duration::from_secs(10), refused), 40);
    assert_eq!(polls_within(Duration::from_secs(70), refused), 100);

    let unhealthy = |failures, _| unhealthy_retry_delay(failures);
    assert_eq!(polls_within(Duration::from_secs(10), unhealthy), 5);
    // One every 5 s would be 60 over the default limit.
    assert_eq!(polls_within(Duration::from_secs(300), unhealthy), 63);
    assert_eq!(unhealthy_retry_delay(u32::MAX), STARTUP_REPORT_INTERVAL);
}
