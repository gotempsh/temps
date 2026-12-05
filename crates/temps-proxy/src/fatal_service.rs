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

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
#[cfg(unix)]
use pingora_core::server::ListenFds;
use pingora_core::server::RuntimeOpts;
use pingora_core::server::ShutdownWatch;
use pingora_core::services::{ServiceReadyNotifier, ServiceWithDependents};
use tracing::error;

/// The exit code of a process whose proxy service failed.
pub const EXIT_PROXY_SERVICE_FAILED: i32 = 1;

/// What to do once the wrapped service has panicked: the service's name and
/// the panic's message. Never returns in production; tests record the call.
pub type OnPanic = Box<dyn Fn(&str, &str) + Send + Sync>;

/// A service whose panic ends the process; see the module docs.
pub struct ExitOnPanic<S> {
    inner: S,
    on_panic: OnPanic,
}

impl<S: ServiceWithDependents> ExitOnPanic<S> {
    /// Wrap `inner`: a panic in it logs why and exits the process.
    pub fn new(inner: S) -> Self {
        Self::with_handler(inner, Box::new(exit_process))
    }

    /// Wrap `inner` with another reaction to its panic (tests).
    fn with_handler(inner: S, on_panic: OnPanic) -> Self {
        Self { inner, on_panic }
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
            Box::new(move |service, reason| {
                recorded
                    .lock()
                    .unwrap()
                    .push((service.to_string(), reason.to_string()));
            }),
        );
        (service, calls)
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
    /// clock) reaches the handler.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn pingoras_own_bind_failure_reaches_the_handler() {
        use pingora_core::apps::ServerApp;
        use pingora_core::protocols::Stream;
        use pingora_core::services::listening::Service;

        struct NoApp;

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

        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = held.local_addr().unwrap().to_string();
        let mut inner = Service::new("Temps HTTP Proxy Service".to_string(), NoApp);
        inner.add_tcp(&address);

        let calls: Calls = Arc::default();
        let recorded = Arc::clone(&calls);
        let mut service = ExitOnPanic::with_handler(
            inner,
            Box::new(move |service, reason| {
                recorded
                    .lock()
                    .unwrap()
                    .push((service.to_string(), reason.to_string()));
            }),
        );
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let (ready_tx, _ready) = tokio::sync::watch::channel(false);
        service
            .start_service(None, shutdown, 1, ServiceReadyNotifier::new(ready_tx))
            .await;

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "Temps HTTP Proxy Service");
        assert!(
            calls[0].1.contains("Failed to build listeners"),
            "{}",
            calls[0].1
        );
        drop(held);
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
