// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Step 9: install the assembled routers where other components reach them,
//! bind the listeners and serve until shutdown.

use super::*;

/// What [`serve`] needs besides the plugins and the assembled routers.
pub(super) struct ServeInputs {
    pub(super) db: Arc<DbConnection>,
    pub(super) config: Arc<ServerConfig>,
    pub(super) cookie_crypto: Arc<CookieCrypto>,
    pub(super) ready_flag: Arc<std::sync::atomic::AtomicBool>,
    pub(super) post_init: PostInit,
    pub(super) upgrade_probe: Option<crate::commands::serve::upgrade_telemetry::UpgradeProbe>,
    pub(super) startup_state: Arc<temps_core::console_startup::ConsoleStartupState>,
    pub(super) release_listeners: temps_core::ReleaseSignal,
    /// Released when this process exits ([`temps_core::HandoffGates::drain`]).
    pub(super) drain: temps_core::ReleaseSignal,
    pub(super) exit: ExitSignal,
    /// `--role=all`: the process that forwards requests here is this one.
    pub(super) proxy_in_process: bool,
}

/// How long the background services that outlive the listeners get to stop.
/// New connections wait for this, so it is short; what they have not sent by
/// then they send after the restart.
const SERVICES_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long sealing the log heads may take. What is not sealed by then stays
/// in the WAL.
const LOG_SEAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long writing the last lines to the WAL may take. New connections wait
/// for it.
const LOG_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The most [`Leaving::run`] takes in a handoff, from the release of the
/// listeners to the end of the background services: its steps that run side by
/// side, then the three that follow one another.
pub(in crate::commands::serve) const LISTENERS_RELEASED_WITHIN: std::time::Duration = longest([
    ExitBounds::RESTART.settling(),
    LOG_SEAL_TIMEOUT,
    CLOUD_ENROLLMENT_SHUTDOWN_GRACE,
])
.saturating_add(ExitBounds::RESTART.late_requests)
.saturating_add(LOG_SYNC_TIMEOUT)
.saturating_add(SERVICES_STOP_TIMEOUT);

const fn longest(durations: [std::time::Duration; 3]) -> std::time::Duration {
    let [mut longest, second, third] = durations;
    if second.as_nanos() > longest.as_nanos() {
        longest = second;
    }
    if third.as_nanos() > longest.as_nanos() {
        longest = third;
    }
    longest
}

/// Start the platform-console listener when configured, hand the console
/// router to the console-proxy dispatcher and the API to external plugins,
/// then bind the public-only, public and admin listeners, flip `/readyz` and
/// serve until the shutdown signal.
pub(super) async fn serve(
    plugin_manager: &PluginManager,
    routers: ConsoleRouters,
    inputs: ServeInputs,
) -> anyhow::Result<()> {
    let ConsoleRouters {
        ingress_app,
        public_app,
        admin_app,
        platform_router,
        console_router,
        plugin_api_router,
        admin_gate_handle,
    } = routers;
    let ServeInputs {
        db,
        config,
        cookie_crypto,
        ready_flag,
        post_init:
            PostInit {
                startup_reporter,
                enrollment_bootstrap,
            },
        upgrade_probe,
        startup_state,
        release_listeners,
        drain,
        exit,
        proxy_in_process,
    } = inputs;
    let server = ConsoleServer::new();

    let platform_fut = match (platform_router, PLATFORM_CONSOLE_ADDR.get()) {
        (Some(router), Some(addr)) => {
            let platform_app = Router::new()
                .nest("/api", router)
                .fallback(serve_original_console)
                .layer(axum::middleware::from_fn(track_server_errors))
                .layer(axum::middleware::from_fn_with_state(
                    admin_gate_handle.clone(),
                    crate::commands::serve::admin_gate::admin_gate,
                ));
            let listener = bind_console_listener(addr).await?;
            info!("Platform console (original temps UI) listening on {addr}");
            // Serving from here on, before the rest of the console is up.
            Some(tokio::spawn(server.serve(listener, platform_app)))
        }
        _ => None,
    };

    info!("Plugin system initialized successfully with static file serving");

    // ADR-045 §3: install the just-assembled `console_router` into a shared
    // slot for the console-proxy dispatcher — the same "shared slot, filled
    // post-construction" shape `RouterHostApi`'s bridge uses just below, and
    // for the same reason: the router does not exist until this point in
    // startup. The Cloud plugin registers the slot (and starts
    // `ConsoleProxyWorker` reading from it) during service registration;
    // this fills it. The fallback only exists for builds without that
    // plugin, so the console still starts — nothing reads the slot then.
    let console_dispatch_slot = match plugin_manager
        .service_context()
        .get_service::<temps_cloud_client::ConsoleDispatchSlot>()
    {
        Some(slot) => slot.as_ref().clone(),
        None => {
            let slot = temps_cloud_client::ConsoleDispatchSlot::new();
            plugin_manager
                .service_context()
                .register_service(Arc::new(slot.clone()));
            slot
        }
    };
    console_dispatch_slot
        .set(Arc::new(temps_cloud_client::ConsoleRouterHandle::new(
            console_router,
        )))
        .await;

    let external_plugins_service = plugin_manager
        .service_context()
        .get_service::<temps_external_plugins::ExternalPluginsService>();
    let cloud_service = plugin_manager
        .service_context()
        .get_service::<CloudService>();

    // Join the channel to the router now that both exist. Plugins connect
    // during startup, before this router could possibly be assembled (it
    // contains the external-plugin routes), so the bridge is installed into
    // a shared slot the channel reads per call rather than passed at
    // connect time.
    if let Some(service) = external_plugins_service.clone() {
        match plugin_manager
            .service_context()
            .get_service::<temps_auth::UserService>()
        {
            Some(user_service) => {
                if let Some(watches) = plugin_manager
                    .service_context()
                    .get_service::<temps_ai_chat::watches::WatchTools>()
                {
                    watches.connect(plugin_api_router.clone());
                }
                service.start_watch_delivery(
                    plugin_api_router.clone(),
                    user_service.clone(),
                    cookie_crypto.clone(),
                );
                let bridge = Arc::new(temps_external_plugins::host_api::RouterHostApi::new(
                    plugin_api_router,
                    db.clone(),
                    cookie_crypto.clone(),
                    user_service,
                ));
                service.set_host_api(bridge).await;
                // Same key the bridge verifies with, so a token this proxy
                // mints is one the channel will accept.
                service.set_actor_crypto(cookie_crypto.clone()).await;
                info!("Plugin platform API bridge installed");
            }
            None => {
                // Say so rather than leaving the slot empty and letting every
                // plugin API call fail with a generic error later.
                tracing::warn!(
                    "UserService is not registered, so plugins cannot call the platform \
                     API over the channel; plugin API calls will be refused"
                );
            }
        }
    }

    let leave = Leaving {
        server: server.clone(),
        exit: exit.clone(),
        release_listeners,
        drain,
        proxy_in_process,
        log_writer: plugin_manager
            .service_context()
            .get_service::<temps_log_aggregator::ChunkWriterService>(),
        enrollment_bootstrap,
        cloud: cloud_service,
        plugins: external_plugins_service,
    }
    .run();

    // Bound before `/readyz` flips, so a proxy that is told the console is
    // ready can already reach the public-only surface.
    let ingress = match (config.public_surface_address(), ingress_app) {
        (Some(address), Some(app)) => {
            let listener = bind_console_listener(address).await?;
            info!(
                "Console PUBLIC-ONLY API server listening on {} (third-party callbacks, ADR-051)",
                address
            );
            Some(server.serve(listener, app))
        }
        _ => None,
    };
    // This process has no such listener when a split console is started without
    // `--console-ingress-address`.
    let ingress_fut = async {
        if let Some(ingress) = ingress {
            ingress.await;
        }
    };
    // Until the console has closed, a proxy in this process keeps serving.
    let _serving = exit.hold_for_console();

    match config.console_admin_address.as_deref() {
        Some(admin_addr) if !admin_addr.is_empty() => {
            // Two-listener mode: public + admin on separate addresses.
            let public_listener = bind_console_listener(&config.console_address).await?;
            info!(
                "Console PUBLIC API server listening on {}",
                config.console_address
            );
            let admin_listener = bind_console_listener(admin_addr).await?;
            info!("Console ADMIN API server listening on {}", admin_addr);

            // Routers, middleware, and both listeners are ready; flip
            // `/readyz` to 200. `ready_signal` already fired earlier, right
            // after plugin init -- see that call site for why the two are
            // deliberately decoupled.
            ready_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            startup_state.mark_running();
            crate::commands::serve::upgrade_telemetry::complete_startup(
                upgrade_probe.as_ref(),
                startup_reporter.as_ref(),
                &config.data_dir,
            );

            // On its own, the public surface has no fallback: an unknown
            // route would be a bare 404. (In single-listener mode the admin
            // app's fallback answers it.)
            let public_app = public_app.fallback(temps_core::api_problems::api_route_not_found);
            let public_fut = server.serve(public_listener, public_app);
            let admin_fut = server.serve(admin_listener, admin_app);

            report_unused_sockets(&config);
            tokio::join!(public_fut, admin_fut, ingress_fut, leave);
        }
        _ => {
            // Single-listener mode (backwards compatible): merge public + admin
            // and serve from `console_address`. Admin gate still applies if
            // configured, but it now gates the merged surface — operators who
            // want network-layer isolation should set TEMPS_CONSOLE_ADMIN_ADDRESS.
            let merged = Router::new().merge(public_app).merge(admin_app);

            let listener = bind_console_listener(&config.console_address).await?;
            info!("Console API server listening on {}", config.console_address);

            // Routers, middleware, and the listener are ready; flip `/readyz`
            // to 200. `ready_signal` already fired earlier, right after
            // plugin init -- see that call site for why the two are
            // deliberately decoupled.
            ready_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            startup_state.mark_running();
            crate::commands::serve::upgrade_telemetry::complete_startup(
                upgrade_probe.as_ref(),
                startup_reporter.as_ref(),
                &config.data_dir,
            );

            let console_fut = server.serve(listener, merged);

            report_unused_sockets(&config);
            tokio::join!(console_fut, ingress_fut, leave);
        }
    }

    if let Some(platform) = platform_fut {
        if let Err(error) = platform.await {
            tracing::error!(%error, "Platform console listener failed");
        }
    }

    info!("Console API server exited");
    Ok(())
}

/// What the console winds down when this process, or its listeners, leave.
struct Leaving {
    server: ConsoleServer,
    exit: ExitSignal,
    release_listeners: temps_core::ReleaseSignal,
    drain: temps_core::ReleaseSignal,
    proxy_in_process: bool,
    /// Seals every unsealed log head so a restart never loses the last minutes
    /// of container logs (ADR-046 §1). The WAL covers crashes; this covers the
    /// ordinary upgrade restart.
    log_writer: Option<Arc<temps_log_aggregator::ChunkWriterService>>,
    enrollment_bootstrap: Option<tokio::task::JoinHandle<()>>,
    cloud: Option<Arc<CloudService>>,
    plugins: Option<Arc<temps_external_plugins::ExternalPluginsService>>,
}

impl Leaving {
    /// Wait for the end, then finish the console's requests and stop the
    /// background services.
    async fn run(self) {
        // Two reasons to stop, and the console treats them the same way: this
        // process exits, and a self-update handing this process's listeners to
        // a successor (ADR-130 step 5). In both cases the console finishes what
        // it is serving, and the background services below are wound down; the
        // difference is only that after a handoff another process picks them
        // straight up.
        let (bounds, exiting) = tokio::select! {
            cause = self.exit.requested() => {
                info!("Exiting because of {cause}: finishing the console's requests...");
                // With the proxy in this process, its connections to the
                // console leave together with the console.
                let bounds = if cause.expects_successor() && !self.proxy_in_process {
                    ExitBounds::RESTART
                } else {
                    ExitBounds::STOP
                };
                (bounds, true)
            }
            () = self.release_listeners.wait() => {
                info!(
                    "Releasing the console listeners to the new version, stopping background \
                     services..."
                );
                (ExitBounds::RESTART, false)
            }
        };
        // Everything slow happens while the console still answers, and side by
        // side: from `close` on, new requests wait for the next process, and a
        // handoff gives all of this one deadline ([`LISTENERS_RELEASED_WITHIN`]).
        tokio::join!(
            settle_and_seal(self.server.settle(&bounds), || async {
                if let Some(writer) = &self.log_writer {
                    writer.flush_all().await;
                }
            }),
            async {
                if exiting {
                    crate::commands::serve::shutdown::drain_before_shutdown(&self.drain).await;
                }
            },
            join_cloud_enrollment_bootstrap(self.enrollment_bootstrap),
        );
        self.server.close(&bounds).await;
        info!("Console listeners closed");
        // Lines of the requests answered during the close: in the file, the
        // next process finds them.
        if let Some(writer) = &self.log_writer {
            if tokio::time::timeout(LOG_SYNC_TIMEOUT, writer.sync_wals())
                .await
                .is_err()
            {
                warn!("Writing the last log lines to the WAL took too long; they may be lost");
            }
        }

        let stop_services = async {
            if let Some(service) = self.cloud {
                service.shutdown().await;
                info!("Managed telemetry mirror shut down");
            }
            if let Some(service) = self.plugins {
                service.shutdown_all().await;
                info!("External plugins shut down");
            }
        };
        if tokio::time::timeout(SERVICES_STOP_TIMEOUT, stop_services)
            .await
            .is_err()
        {
            warn!(
                timeout_secs = SERVICES_STOP_TIMEOUT.as_secs(),
                "Background services are still stopping; leaving without them"
            );
        }
    }
}

/// Wait for `settle` while `seal` moves the log heads into storage, then seal
/// what the requests `settle` waited for have written since. The first pass
/// has most of the work and costs no time of its own; both share
/// [`LOG_SEAL_TIMEOUT`].
async fn settle_and_seal<F: std::future::Future<Output = ()>>(
    settle: impl std::future::Future<Output = ()>,
    seal: impl Fn() -> F,
) {
    let deadline = tokio::time::Instant::now() + LOG_SEAL_TIMEOUT;
    let (_, first) = tokio::join!(settle, tokio::time::timeout_at(deadline, seal()));
    let sealed = first.is_ok() && tokio::time::timeout_at(deadline, seal()).await.is_ok();
    if sealed {
        info!("Log heads sealed");
    } else {
        warn!(
            timeout_secs = LOG_SEAL_TIMEOUT.as_secs(),
            "Sealing log heads took too long; unsealed lines stay in the WAL"
        );
    }
}

/// Say which sockets the service manager passed that nothing listens on, once
/// every listener is bound.
fn report_unused_sockets(config: &ServerConfig) {
    crate::inherited_sockets::report_unused(
        &crate::commands::serve::topology::console_listener_addresses(config),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A request in progress when the exit began may still store log lines.
    #[tokio::test(start_paused = true)]
    async fn lines_written_while_requests_finish_are_sealed() {
        let (written, sealed) = (AtomicUsize::new(1), AtomicUsize::new(0));
        let settle = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            written.store(2, Ordering::Relaxed);
        };
        settle_and_seal(settle, || async {
            sealed.store(written.load(Ordering::Relaxed), Ordering::Relaxed);
        })
        .await;
        assert_eq!(sealed.into_inner(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_storage_holds_the_exit_up_only_so_long() {
        for seconds_per_pass in [15, 3600] {
            let started = tokio::time::Instant::now();
            settle_and_seal(tokio::time::sleep(ExitBounds::RESTART.settling()), || {
                tokio::time::sleep(Duration::from_secs(seconds_per_pass))
            })
            .await;
            assert!(started.elapsed() <= LOG_SEAL_TIMEOUT + Duration::from_millis(10));
        }
    }
}
