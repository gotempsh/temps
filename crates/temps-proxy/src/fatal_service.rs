// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A Pingora service whose panic ends the whole process.
//!
//! Pingora runs each service on its own runtime and threads. When a service
//! panics, most often because its listeners cannot bind (`Failed to build
//! listeners`, after Pingora's bind retries), only that service's task
//! unwinds: the process, the console and every background task keep running.
//! The public ports then stay closed while the service manager reports the
//! process as healthy and never restarts it, and an upgrade that broke them
//! looks successful (issue #2251).
//!
//! [`ExitOnPanic`] wraps a service so that such a panic is logged with its
//! reason and then ends the process with [`EXIT_PROXY_SERVICE_FAILED`]. The
//! service manager sees the failure and restarts Temps, and an upgrade that
//! cannot serve its ports is visible as one.
//!
//! It also reports when the service holds every one of its listeners
//! ([`ListenersBound`]): Pingora records each socket it binds in the listen
//! table it hands the service, under the address it was configured with, so a
//! full table means this process listens on all of them. A connection test
//! alone cannot tell: another program on the port, or the moment the startup
//! check binds it, would answer too.

use std::any::Any;
use std::net::TcpListener;
#[cfg(unix)]
use std::os::fd::IntoRawFd;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
#[cfg(unix)]
use pingora_core::server::ListenFds;
use pingora_core::server::RuntimeOpts;
use pingora_core::server::ShutdownWatch;
use pingora_core::services::{ServiceReadyNotifier, ServiceWithDependents};
use tokio::sync::watch;
use tracing::{error, info};

/// How often the listen table is read while the service binds.
const BOUND_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Whether a wrapped service holds every listener it was configured with,
/// bound by this process. Clones share one state; it only ever turns true.
#[derive(Debug, Clone)]
pub struct ListenersBound {
    bound: Arc<watch::Sender<bool>>,
}

impl Default for ListenersBound {
    fn default() -> Self {
        Self::new()
    }
}

impl ListenersBound {
    pub fn new() -> Self {
        Self {
            bound: Arc::new(watch::channel(false).0),
        }
    }

    /// Record that the listeners are bound. [`ExitOnPanic`] calls it; public
    /// for a caller that binds its listeners some other way.
    pub fn mark(&self) {
        self.bound.send_replace(true);
    }

    /// Whether the listeners are bound now.
    pub fn is_bound(&self) -> bool {
        *self.bound.borrow()
    }

    /// Wait up to `timeout` for the listeners to be bound; whether they are.
    pub async fn wait(&self, timeout: Duration) -> bool {
        let mut bound = self.bound.subscribe();
        tokio::time::timeout(timeout, async {
            bound.wait_for(|bound| *bound).await.is_ok()
        })
        .await
        .unwrap_or(false)
    }
}

/// Mark `bound` once every one of `addresses` is in `fds`, the table Pingora
/// adds each socket it binds to.
#[cfg(unix)]
async fn watch_listen_table(fds: ListenFds, addresses: Vec<String>, bound: ListenersBound) {
    loop {
        let all = {
            let table = fds.lock();
            addresses.iter().all(|address| table.get(address).is_some())
        };
        if all {
            info!(addresses = ?addresses, "the proxy service holds all its listeners");
            bound.mark();
            return;
        }
        tokio::time::sleep(BOUND_POLL_INTERVAL).await;
    }
}

/// The exit code of a process whose proxy service failed.
pub const EXIT_PROXY_SERVICE_FAILED: i32 = 1;

/// What to do once the wrapped service has panicked: the service's name and
/// the panic's message. Never returns in production; tests record the call.
pub type OnPanic = Box<dyn Fn(&str, &str) + Send + Sync>;

/// A service whose panic ends the process; see the module docs.
pub struct ExitOnPanic<S> {
    inner: S,
    on_panic: OnPanic,
    bound: ListenersBound,
    /// A listener this process has bound already, and the address the service
    /// is configured with for it.
    held: Option<(String, TcpListener)>,
}

impl<S: ServiceWithDependents> ExitOnPanic<S> {
    /// Wrap `inner`: a panic in it logs why and exits the process, and
    /// `bound` turns true once it holds all its listeners.
    pub fn new(inner: S, bound: ListenersBound) -> Self {
        Self::with_handler(inner, bound, Box::new(exit_process))
    }

    /// Wrap `inner` with another reaction to its panic (tests).
    fn with_handler(inner: S, bound: ListenersBound, on_panic: OnPanic) -> Self {
        Self {
            inner,
            on_panic,
            bound,
            held: None,
        }
    }

    /// Serve `address` on `listener`, which must not block, instead of
    /// binding it at the start. It goes into Pingora's listen table, where a
    /// socket from a graceful upgrade is too, so the port is never free
    /// between choosing it and accepting on it. `address` is the text the
    /// service was given for this listener.
    pub fn holding(mut self, address: String, listener: TcpListener) -> Self {
        self.held = Some((address, listener));
        self
    }
}

/// Log the failure and end the process, so the service manager restarts it.
fn exit_process(service: &str, reason: &str) {
    error!(
        service,
        reason,
        exit_code = EXIT_PROXY_SERVICE_FAILED,
        "the proxy service stopped with a panic, so its ports are no longer served; exiting so \
         the service manager restarts Temps. A bind error means another program holds the \
         port: find it with `sudo ss -ltnp 'sport = :<port>'`"
    );
    std::process::exit(EXIT_PROXY_SERVICE_FAILED);
}

/// The text of a panic payload: `panic!` with a literal yields `&str`, with
/// formatting a `String`, and `expect` on an error a `String` too.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "a panic without a message".to_string()
    }
}

#[async_trait]
impl<S: ServiceWithDependents> ServiceWithDependents for ExitOnPanic<S> {
    async fn start_service(
        &mut self,
        #[cfg(unix)] fds: Option<ListenFds>,
        shutdown: ShutdownWatch,
        listeners_per_fd: usize,
        ready_notifier: ServiceReadyNotifier,
    ) {
        // Without a listen table the socket is closed here, and Pingora binds
        // the address itself.
        let held = self.held.take();
        #[cfg(unix)]
        if let (Some((address, listener)), Some(fds)) = (held, &fds) {
            let mut table = fds.lock();
            if table.get(&address).is_none() {
                // The table owns the descriptor from here on.
                table.add(address, listener.into_raw_fd());
            }
        }
        #[cfg(not(unix))]
        drop(held);
        // Runs beside the service, which binds its listeners first thing.
        #[cfg(unix)]
        let watcher = match (&fds, self.inner.listen_addresses()) {
            (Some(fds), Some(addresses)) if !addresses.is_empty() => Some(tokio::spawn(
                watch_listen_table(fds.clone(), addresses, self.bound.clone()),
            )),
            _ => None,
        };
        // Unwind safety: on a panic nothing of `inner` is used again, since
        // the process ends.
        let run = AssertUnwindSafe(self.inner.start_service(
            #[cfg(unix)]
            fds,
            shutdown,
            listeners_per_fd,
            ready_notifier,
        ))
        .catch_unwind()
        .await;
        #[cfg(unix)]
        if let Some(watcher) = watcher {
            watcher.abort();
        }
        if let Err(payload) = run {
            (self.on_panic)(self.inner.name(), &panic_message(payload.as_ref()));
        }
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn threads(&self) -> Option<usize> {
        self.inner.threads()
    }

    fn runtime_opts_override(&self, global: &RuntimeOpts) -> Option<RuntimeOpts> {
        self.inner.runtime_opts_override(global)
    }

    fn on_startup_delay(&self, time_waited: Duration) {
        self.inner.on_startup_delay(time_waited)
    }

    fn listen_addresses(&self) -> Option<Vec<String>> {
        self.inner.listen_addresses()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A service that panics the way Pingora's does when a port is taken,
    /// or returns as on shutdown.
    struct FakeService {
        panic_with: Option<String>,
        addresses: Vec<String>,
    }

    #[async_trait]
    impl ServiceWithDependents for FakeService {
        async fn start_service(
            &mut self,
            #[cfg(unix)] _fds: Option<ListenFds>,
            _shutdown: ShutdownWatch,
            _listeners_per_fd: usize,
            _ready_notifier: ServiceReadyNotifier,
        ) {
            tokio::task::yield_now().await;
            if let Some(message) = &self.panic_with {
                panic!("{message}");
            }
        }

        fn name(&self) -> &str {
            "Temps HTTP Proxy Service"
        }

        fn threads(&self) -> Option<usize> {
            Some(3)
        }

        fn listen_addresses(&self) -> Option<Vec<String>> {
            Some(self.addresses.clone())
        }
    }

    type Calls = Arc<Mutex<Vec<(String, String)>>>;

    fn wrapped(panic_with: Option<&str>) -> (ExitOnPanic<FakeService>, Calls) {
        let calls: Calls = Arc::default();
        let recorded = Arc::clone(&calls);
        let service = ExitOnPanic::with_handler(
            FakeService {
                panic_with: panic_with.map(str::to_string),
                addresses: vec!["0.0.0.0:80".to_string(), "0.0.0.0:443".to_string()],
            },
            ListenersBound::new(),
            Box::new(move |service, reason| {
                recorded
                    .lock()
                    .unwrap()
                    .push((service.to_string(), reason.to_string()));
            }),
        );
        (service, calls)
    }

    /// Pingora's own listening service, with an app that drops every
    /// connection: what the proxy service is built on.
    #[cfg(unix)]
    mod pingora_service {
        use super::*;
        use pingora_core::apps::ServerApp;
        use pingora_core::protocols::Stream;
        use pingora_core::services::listening::Service;

        pub(super) struct NoApp;

        #[async_trait]
        impl ServerApp for NoApp {
            async fn process_new(
                self: &Arc<Self>,
                _session: Stream,
                _shutdown: &ShutdownWatch,
            ) -> Option<Stream> {
                None
            }
        }

        /// A listening service on `address`, wrapped, recording panics.
        pub(super) fn on(address: &str) -> (ExitOnPanic<Service<NoApp>>, ListenersBound, Calls) {
            let mut inner = Service::new("Temps HTTP Proxy Service".to_string(), NoApp);
            inner.add_tcp(address);
            let calls: Calls = Arc::default();
            let recorded = Arc::clone(&calls);
            let bound = ListenersBound::new();
            let service = ExitOnPanic::with_handler(
                inner,
                bound.clone(),
                Box::new(move |service, reason| {
                    recorded
                        .lock()
                        .unwrap()
                        .push((service.to_string(), reason.to_string()));
                }),
            );
            (service, bound, calls)
        }

        /// The listen table Pingora hands a service, empty as on a start
        /// that is not a graceful upgrade.
        pub(super) fn fds() -> ListenFds {
            // The mutex is Pingora's own `parking_lot` version: built through
            // `From` so its type comes from `ListenFds`.
            Arc::new(pingora_core::server::Fds::new().into())
        }
    }

    async fn start(service: &mut ExitOnPanic<FakeService>) {
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let (ready_tx, _ready) = tokio::sync::watch::channel(false);
        service
            .start_service(
                #[cfg(unix)]
                None,
                shutdown,
                1,
                ServiceReadyNotifier::new(ready_tx),
            )
            .await;
    }

    /// Issue #2251: the panic Pingora raises when the public port is taken
    /// reaches the handler, with the service's name and the bind error,
    /// instead of ending one thread while the process keeps running.
    #[tokio::test]
    async fn a_listener_build_panic_reaches_the_handler_with_its_reason() {
        let (mut service, calls) = wrapped(Some(
            "Failed to build listeners: Error { etype: BindError, context: \"bind() failed, \
             after retries, 0.0.0.0:80 still in use\" }",
        ));
        start(&mut service).await;
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "Temps HTTP Proxy Service");
        assert!(
            calls[0].1.contains("0.0.0.0:80 still in use"),
            "{}",
            calls[0].1
        );
    }

    /// Pingora's own listening service, told to listen on a port another
    /// socket already holds: its real `Failed to build listeners` panic
    /// (after its 30 one-second bind retries, skipped here by the paused
    /// clock) reaches the handler, and the listeners never count as bound
    /// although something answers on the port.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn pingoras_own_bind_failure_reaches_the_handler() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = held.local_addr().unwrap().to_string();
        let (mut service, bound, calls) = pingora_service::on(&address);

        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let (ready_tx, _ready) = tokio::sync::watch::channel(false);
        service
            .start_service(
                Some(pingora_service::fds()),
                shutdown,
                1,
                ServiceReadyNotifier::new(ready_tx),
            )
            .await;

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "Temps HTTP Proxy Service");
        assert!(
            calls[0].1.contains("Failed to build listeners"),
            "{}",
            calls[0].1
        );
        assert!(
            !bound.is_bound(),
            "another program's socket must not count as the proxy's"
        );
        drop(held);
    }

    /// A port that was bound when it was chosen stays this process's until it
    /// stops: whatever else on the machine wants it (a second server, a worker
    /// agent) is refused before the service starts and while it runs, and a
    /// visitor who came in between is served.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_held_listener_is_served_and_never_let_go() {
        use tokio::io::AsyncReadExt;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (service, bound, calls) = pingora_service::on(&address);
        let mut service = service.holding(address.clone(), listener);

        let refused = |when: &str| {
            let error = std::net::TcpListener::bind(&address).expect_err(when);
            assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse, "{when}");
        };
        refused("before the service starts");
        let mut early = tokio::net::TcpStream::connect(&address).await.unwrap();

        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let (ready_tx, _ready) = tokio::sync::watch::channel(false);
        let fds = pingora_service::fds();
        let table = Arc::clone(&fds);
        let running = tokio::spawn(async move {
            service
                .start_service(Some(fds), shutdown, 1, ServiceReadyNotifier::new(ready_tx))
                .await;
        });
        assert!(bound.wait(Duration::from_secs(10)).await);
        refused("while the service runs");
        assert!(
            table.lock().get(&address).is_some(),
            "a graceful upgrade hands over what is in the table"
        );

        // `NoApp` ends every connection it accepts.
        let mut late = tokio::net::TcpStream::connect(&address).await.unwrap();
        for connection in [&mut early, &mut late] {
            let read = tokio::time::timeout(Duration::from_secs(10), connection.read(&mut [0; 1]))
                .await
                .expect("the service accepts on the socket it was given");
            assert_eq!(read.unwrap(), 0);
        }

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("the service ends on shutdown")
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    /// A port Pingora binds itself is reported bound, and the service still
    /// ends cleanly on shutdown.
    #[cfg(unix)]
    #[tokio::test]
    async fn listeners_pingora_binds_are_reported_bound() {
        let address = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().to_string()
        };
        let (mut service, bound, calls) = pingora_service::on(&address);
        assert!(!bound.is_bound());

        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let (ready_tx, _ready) = tokio::sync::watch::channel(false);
        let fds = pingora_service::fds();
        let running = tokio::spawn(async move {
            service
                .start_service(Some(fds), shutdown, 1, ServiceReadyNotifier::new(ready_tx))
                .await;
        });

        assert!(bound.wait(Duration::from_secs(10)).await, "never bound");
        tokio::net::TcpStream::connect(&address)
            .await
            .expect("the proxy's own listener accepts");

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("the service ends on shutdown")
            .unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_service_that_ends_normally_does_not_exit() {
        let (mut service, calls) = wrapped(None);
        start(&mut service).await;
        assert!(calls.lock().unwrap().is_empty());
    }

    /// Pingora reads these from the wrapper: the thread count sizes the
    /// service's runtime, and the listen addresses select the sockets a
    /// graceful upgrade hands over.
    #[test]
    fn the_wrapper_reports_what_the_service_reports() {
        let (service, _) = wrapped(None);
        assert_eq!(service.name(), "Temps HTTP Proxy Service");
        assert_eq!(service.threads(), Some(3));
        assert_eq!(
            service.listen_addresses(),
            Some(vec!["0.0.0.0:80".to_string(), "0.0.0.0:443".to_string()])
        );
    }

    #[test]
    fn panic_messages_are_read_from_both_payload_kinds() {
        let literal: Box<dyn Any + Send> = Box::new("literal");
        let formatted: Box<dyn Any + Send> = Box::new(String::from("formatted"));
        let other: Box<dyn Any + Send> = Box::new(7_u8);
        assert_eq!(panic_message(literal.as_ref()), "literal");
        assert_eq!(panic_message(formatted.as_ref()), "formatted");
        assert_eq!(panic_message(other.as_ref()), "a panic without a message");
    }
}
