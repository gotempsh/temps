// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Why and when this process leaves: Ctrl+C, SIGTERM (`systemctl stop` and
//! `restart`, `docker stop`), or an update that restarts it on the new binary.
//!
//! All three finish the requests in progress before the process exits. Whoever
//! serves waits on [`ExitSignal::requested`]; the updater asks for the exit
//! with [`ExitSignal::exit_for_update`] instead of ending the process itself.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use temps_core::ReleaseSignal;
use tokio::sync::watch;
use tracing::{error, info, warn};

/// Ends a process whose graceful exit after an update got stuck. Above the
/// sum of every bound on that path, and below systemd's default stop timeout
/// of 90 s, which the operator's own `systemctl restart` gets.
const UPDATE_EXIT_DEADLINE: Duration = Duration::from_secs(75);

/// How long blocking work may go on after Ctrl+C.
const BLOCKING_WORK_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the proxy of a `--role=all` process keeps serving applications
/// while the console in the same process finishes its requests.
pub(crate) const CONSOLE_EXIT_TIMEOUT: Duration = Duration::from_secs(60);

/// What asked this process to leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitCause {
    /// Ctrl+C / SIGINT.
    Interrupt,
    /// SIGTERM.
    Terminate,
    /// The binary was replaced and the supervisor starts the new one once
    /// this process exits with `code`.
    Update { code: i32 },
}

impl ExitCause {
    /// Whether a new process is expected to take over right away, so clients
    /// that keep connections open are worth waiting for.
    pub(crate) fn expects_successor(self) -> bool {
        matches!(self, Self::Terminate | Self::Update { .. })
    }
}

impl std::fmt::Display for ExitCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interrupt => f.write_str("Ctrl+C"),
            Self::Terminate => f.write_str("SIGTERM"),
            Self::Update { .. } => f.write_str("the restart onto an updated binary"),
        }
    }
}

/// Shared by everything in the process that serves. Clones share one state.
#[derive(Debug, Clone)]
pub(crate) struct ExitSignal {
    update: Arc<watch::Sender<Option<ExitCause>>>,
    /// Held by the console while it serves, so the proxy in the same process
    /// can go on serving applications until the console is done.
    console: ReleaseSignal,
    /// What [`ExitSignal::requested`] first resolved with.
    cause: Arc<OnceLock<ExitCause>>,
}

impl ExitSignal {
    pub(crate) fn new() -> Self {
        Self {
            update: Arc::new(watch::channel(None).0),
            console: ReleaseSignal::pending(),
            cause: Arc::new(OnceLock::new()),
        }
    }

    /// Resolves when this process should finish what it is doing and exit.
    ///
    /// The signal handlers are installed by the first call, never earlier: a
    /// process that is not serving yet has nothing to finish, and SIGTERM
    /// ends it at once as it always did.
    pub(crate) async fn requested(&self) -> ExitCause {
        let mut update = self.update.subscribe();
        let update = async {
            loop {
                if let Some(cause) = *update.borrow_and_update() {
                    return cause;
                }
                if update.changed().await.is_err() {
                    // Unreachable while `self` holds the sender.
                    std::future::pending::<()>().await;
                }
            }
        };
        let cause = tokio::select! {
            cause = update => cause,
            () = interrupted() => ExitCause::Interrupt,
            () = terminated() => ExitCause::Terminate,
        };
        *self.cause.get_or_init(|| cause)
    }

    /// Leave for the supervisor to start the replaced binary: ask everything
    /// that serves to finish, then exit with `code`.
    ///
    /// Returns only if the graceful exit did not end the process in time; the
    /// caller must then end it.
    pub(crate) async fn exit_for_update(&self, code: i32) {
        self.update.send_replace(Some(ExitCause::Update { code }));
        tokio::time::sleep(UPDATE_EXIT_DEADLINE).await;
        warn!(
            timeout_secs = UPDATE_EXIT_DEADLINE.as_secs(),
            "The process did not finish its requests in time after the update; exiting now"
        );
    }

    /// The exit status an update asked for, if one did.
    fn update_exit_code(&self) -> Option<i32> {
        match *self.update.borrow() {
            Some(ExitCause::Update { code }) => Some(code),
            _ => None,
        }
    }

    /// The last thing `temps serve` does: end `runtime` and return `result`,
    /// or exit with the status an update asked for. An operator's Ctrl+C gives
    /// blocking work a moment to end; on every other exit a new process is
    /// waiting to be started, so nothing is waited for.
    pub(crate) fn leave(
        &self,
        runtime: tokio::runtime::Runtime,
        result: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if let Some(code) = self.update_exit_code() {
            if let Err(error) = &result {
                error!("Temps stopped with an error while restarting for an update: {error:#}");
            }
            crate::otel_export::shutdown_blocking();
            info!(
                exit_status = code,
                "Exiting for the supervisor to start the new version"
            );
            std::process::exit(code);
        }
        if self
            .cause
            .get()
            .is_some_and(|cause| cause.expects_successor())
        {
            runtime.shutdown_background();
        } else {
            runtime.shutdown_timeout(BLOCKING_WORK_TIMEOUT);
        }
        result
    }

    /// Say that the console serves, until the returned hold is dropped.
    pub(crate) fn hold_for_console(&self) -> temps_core::ReleaseHold {
        self.console.hold("console")
    }

    /// Wait until the console in this process, if it serves, has finished.
    pub(crate) async fn console_finished(&self) {
        if !self.console.release(CONSOLE_EXIT_TIMEOUT).await.is_empty() {
            warn!(
                timeout_secs = CONSOLE_EXIT_TIMEOUT.as_secs(),
                "The console is still finishing its requests; exiting without it"
            );
        }
    }
}

async fn interrupted() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        // Without a handler there is no Ctrl+C to wait for: SIGINT keeps its
        // default disposition and the process keeps serving.
        error!(%error, "Failed to listen for Ctrl+C, so it ends the process at once");
        std::future::pending::<()>().await;
    }
}

#[cfg(unix)]
async fn terminated() {
    use tokio::signal::unix::{signal, SignalKind};

    match signal(SignalKind::terminate()) {
        Ok(mut signals) => {
            signals.recv().await;
        }
        Err(error) => {
            error!(%error, "Failed to listen for SIGTERM, so it ends the process at once");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(not(unix))]
async fn terminated() {
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_update_reaches_every_waiter_with_its_exit_status() {
        let exit = ExitSignal::new();
        assert_eq!(exit.update_exit_code(), None);
        let waiters = [exit.clone(), exit.clone()]
            .map(|exit| tokio::spawn(async move { exit.requested().await }));

        let updater = exit.clone();
        let update = tokio::spawn(async move { updater.exit_for_update(75).await });

        for waiter in waiters {
            assert_eq!(waiter.await.unwrap(), ExitCause::Update { code: 75 });
        }
        // Asked after the fact, by something that starts serving late.
        assert_eq!(exit.requested().await, ExitCause::Update { code: 75 });
        assert_eq!(exit.update_exit_code(), Some(75));
        // The updater keeps the process from outliving the update forever.
        tokio::time::timeout(UPDATE_EXIT_DEADLINE * 2, update)
            .await
            .expect("the deadline must end the wait")
            .unwrap();
    }

    #[tokio::test]
    async fn the_proxy_waits_for_a_console_that_serves_and_for_no_other() {
        let exit = ExitSignal::new();
        tokio::time::timeout(Duration::from_secs(1), exit.console_finished())
            .await
            .expect("no console is serving");

        let hold = exit.hold_for_console();
        let mut finished = std::pin::pin!(exit.console_finished());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), finished.as_mut())
                .await
                .is_err(),
            "the console still serves"
        );
        drop(hold);
        tokio::time::timeout(Duration::from_secs(1), finished)
            .await
            .expect("the console has finished");
    }
}
