// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Local Screenshot Provider using Headless Chrome

use async_trait::async_trait;
use headless_chrome::{Browser, LaunchOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use temps_core::log_transitions::{FailureLatch, FailureLog, DEFAULT_REMINDER_INTERVAL};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, error, info, warn};

use crate::chromium_installer::{chromium_executable, CHROMIUM_REVISION};
use crate::error::{ScreenshotError, ScreenshotResult};
use crate::pinning_proxy::{system_lookup, Lookup, PinningProxy};
use crate::provider::ScreenshotProvider;
use crate::request_policy::{RequestDecision, RequestPolicy};

/// `chromium_installer` downloads and caches a Chromium build to a shared
/// path on first use, from inside the launch closure. Launching two browsers
/// concurrently before that download completes races on the same cached
/// executable and can fail with a `Text file busy` exec error, or duplicate
/// the download. This can happen
/// in production, not just in tests: `ScreenshotService::new()` probes
/// availability from a background task, and a `TakeScreenshotJob` can call
/// `check_provider_availability()`/`capture_screenshot()` around the same
/// time. Serialize every real Chrome launch process-wide so concurrent
/// callers can't race on it.
///
/// `Arc`-wrapped (rather than a bare `&'static AsyncMutex`) so a guard can be
/// moved into a detached task and held for as long as the actual launch is
/// running -- see `check_availability`'s use of `lock_owned()`.
static CHROME_LAUNCH_LOCK: LazyLock<Arc<AsyncMutex<()>>> =
    LazyLock::new(|| Arc::new(AsyncMutex::new(())));

/// Run blocking `work` while holding `lock` for exactly as long as it runs.
///
/// The guard is moved into the blocking task rather than kept on the caller's
/// stack, because dropping the returned future (a timeout, a cancelled
/// request) does not stop work already running on a blocking thread.
async fn run_blocking_holding_lock<T, F>(
    lock: Arc<AsyncMutex<()>>,
    work: F,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let guard = lock.lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        work()
    })
    .await
}

/// Whether headless Chrome is currently failing to launch on this host.
///
/// Chrome is an optional dependency: hosts without it simply don't get local
/// deployment screenshots (or switch to a remote provider in Settings). It is
/// reported once at WARN when first observed, with the fix, plus an hourly
/// reminder — not as an ERROR on every availability probe and every
/// deployment's screenshot attempt.
static CHROME_UNAVAILABLE: ChromeStatus = ChromeStatus::new();

/// Whether Chrome is currently failing to launch, and the last reason why.
///
/// The reason is kept so a probe that cannot run its own launch -- because
/// an earlier one is still holding the launch lock -- can still answer with
/// what is known instead of waiting for that launch.
struct ChromeStatus {
    latch: FailureLatch,
    reason: std::sync::Mutex<Option<String>>,
}

impl ChromeStatus {
    const fn new() -> Self {
        Self {
            latch: FailureLatch::new(DEFAULT_REMINDER_INTERVAL),
            reason: std::sync::Mutex::new(None),
        }
    }

    fn is_failing(&self) -> bool {
        self.latch.is_failing()
    }

    /// The reason recorded with the latest failure, while Chrome is failing.
    fn failure_reason(&self) -> Option<String> {
        if !self.is_failing() {
            return None;
        }
        self.reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_reason(&self, reason: Option<String>) {
        *self
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
    }
}

/// Report that Chrome could not be launched. `reason` should name the fix.
fn report_chrome_unavailable(status: &ChromeStatus, reason: &str) -> FailureLog {
    status.set_reason(Some(reason.to_string()));
    let outcome = status.latch.record_failure();
    match outcome {
        FailureLog::Started => warn!(
            "Local screenshots are unavailable: headless Chrome could not be launched: {}",
            reason
        ),
        FailureLog::Reminder { consecutive } => warn!(
            consecutive_failures = consecutive,
            "Local screenshots are still unavailable: headless Chrome could not be launched: {}",
            reason
        ),
        FailureLog::Suppressed { consecutive } => debug!(
            consecutive_failures = consecutive,
            "Headless Chrome is still unavailable: {}", reason
        ),
    }
    outcome
}

/// Report that Chrome launched, logging the recovery if it had been failing.
fn report_chrome_available(status: &ChromeStatus) {
    status.set_reason(None);
    if let Some(failures) = status.latch.record_success() {
        info!(
            previous_failures = failures,
            "Headless Chrome is available again; local screenshots are enabled"
        );
    }
}

/// Whether Chromium's own sandbox can start on this host.
const SANDBOX_UNKNOWN: u8 = 0;
const SANDBOX_WORKS: u8 = 1;
const SANDBOX_UNAVAILABLE: u8 = 2;
static SANDBOX_STATE: AtomicU8 = AtomicU8::new(SANDBOX_UNKNOWN);

/// Why Chromium could not be started. The reasons carry the text of the
/// browser library's own error, which is not a type this crate can name.
#[derive(Debug, thiserror::Error)]
enum ChromeLaunchError {
    #[error("failed to build launch options: {reason}")]
    InvalidOptions { reason: String },
    /// `sandboxed` is whether the failure being reported was a start with
    /// Chromium's own sandbox on (the first failure is reported when both
    /// the sandboxed and the unsandboxed start fail).
    #[error("failed to launch browser: {reason}")]
    LaunchFailed { sandboxed: bool, reason: String },
}

/// Why the request filter could not be put on a tab.
#[derive(Debug, thiserror::Error)]
enum RequestFilterError {
    #[error("failed to install the request filter: {reason}")]
    InstallHandler { reason: String },
    #[error("failed to enable request filtering: {reason}")]
    EnableFetch { reason: String },
}

/// A loopback port nothing is listening on right now, for a launch that must
/// not be retried by the browser library.
fn free_loopback_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .ok()
}

/// Launch Chromium with its own sandbox on, falling back to no sandbox when it
/// cannot start (typically as root inside a container, or without the user
/// namespaces it needs). The fallback is logged once at WARN, and remembered
/// so later launches do not first try a sandbox that is known not to start.
///
/// With `proxy_server`, every connection the browser opens goes through that
/// proxy (see [`crate::pinning_proxy`]): loopback included, which Chromium
/// otherwise connects to directly, and WebRTC, which otherwise sends UDP
/// straight to any address a page names.
///
/// The browser library waits up to 30 seconds for a starting Chromium to print
/// its DevTools address, and when none comes it starts another process, up to
/// eleven times. Chromium whose sandbox cannot start (no user namespaces, as a
/// non-root user) exits without printing it, so the sandboxed trial is given a
/// fixed port: the library then reports the failure after the one wait
/// instead of repeating it, and the unsandboxed launch follows.
fn launch_chrome(
    chrome_path: Option<PathBuf>,
    idle_timeout: Duration,
    window_size: Option<(u32, u32)>,
    proxy_server: Option<&str>,
    extra_args: &[String],
) -> Result<Browser, ChromeLaunchError> {
    let mut proxy_args: Vec<&std::ffi::OsStr> = if proxy_server.is_some() {
        vec![
            std::ffi::OsStr::new("--proxy-bypass-list=<-loopback>"),
            std::ffi::OsStr::new("--force-webrtc-ip-handling-policy=disable_non_proxied_udp"),
        ]
    } else {
        Vec::new()
    };
    proxy_args.extend(extra_args.iter().map(std::ffi::OsStr::new));
    let options = |sandbox: bool| {
        LaunchOptions::default_builder()
            .port(if sandbox { free_loopback_port() } else { None })
            .path(chrome_path.clone())
            .headless(true) // Must be headless for server environments
            .sandbox(sandbox)
            .idle_browser_timeout(idle_timeout)
            .window_size(window_size)
            .proxy_server(proxy_server)
            .args(proxy_args.clone())
            .build()
            .map_err(|error| ChromeLaunchError::InvalidOptions {
                reason: error.to_string(),
            })
    };

    if SANDBOX_STATE.load(Ordering::Relaxed) != SANDBOX_UNAVAILABLE {
        match Browser::new(options(true)?) {
            Ok(browser) => {
                SANDBOX_STATE.store(SANDBOX_WORKS, Ordering::Relaxed);
                return Ok(browser);
            }
            Err(sandboxed_error) => {
                return match Browser::new(options(false)?) {
                    Ok(browser) => {
                        if SANDBOX_STATE.swap(SANDBOX_UNAVAILABLE, Ordering::Relaxed)
                            != SANDBOX_UNAVAILABLE
                        {
                            warn!(
                                "Chromium could not start with its sandbox ({sandboxed_error}); \
                                 local screenshots now run it without the sandbox. Requests the \
                                 captured page makes are still limited to its own address and \
                                 public addresses. Run Temps as a non-root user, or enable user \
                                 namespaces, to keep the sandbox on."
                            );
                        }
                        Ok(browser)
                    }
                    // Not a sandbox problem: report the first, sandboxed, failure.
                    Err(_) => Err(ChromeLaunchError::LaunchFailed {
                        sandboxed: true,
                        reason: sandboxed_error.to_string(),
                    }),
                };
            }
        }
    }
    Browser::new(options(false)?).map_err(|error| ChromeLaunchError::LaunchFailed {
        sandboxed: false,
        reason: error.to_string(),
    })
}

/// Limit what the page in `tab` may request to its own address and public
/// addresses. Fails closed: when the filter cannot be installed the capture
/// does not run.
fn restrict_page_requests(
    tab: &headless_chrome::Tab,
    policy: RequestPolicy,
    blocked: Arc<std::sync::atomic::AtomicUsize>,
) -> Result<(), RequestFilterError> {
    use headless_chrome::browser::tab::RequestPausedDecision;
    use headless_chrome::protocol::cdp::Fetch::{FailRequest, RequestPattern, RequestStage};
    use headless_chrome::protocol::cdp::Network::ErrorReason;

    tab.enable_request_interception(Arc::new(
        move |_transport,
              _session,
              event: headless_chrome::protocol::cdp::Fetch::events::RequestPausedEvent| {
            match policy.decide(&event.params.request.url) {
                RequestDecision::Allow => RequestPausedDecision::Continue(None),
                RequestDecision::Block { reason } => {
                    blocked.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "Blocked a request made by the page being captured: {} ({})",
                        redact_for_log(&event.params.request.url),
                        reason
                    );
                    RequestPausedDecision::Fail(FailRequest {
                        request_id: event.params.request_id,
                        error_reason: ErrorReason::BlockedByClient,
                    })
                }
            }
        },
    ))
    .map_err(|error| RequestFilterError::InstallHandler {
        reason: error.to_string(),
    })?;
    tab.enable_fetch(
        Some(&[RequestPattern {
            url_pattern: Some("*".to_string()),
            resource_Type: None,
            request_stage: Some(RequestStage::Request),
        }]),
        None,
    )
    .map_err(|error| RequestFilterError::EnableFetch {
        reason: error.to_string(),
    })?;
    Ok(())
}

/// A request URL for the log without its query string or credentials.
fn redact_for_log(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => "(unparseable URL)".to_string(),
    }
}

/// Local screenshot provider using headless Chrome
pub struct LocalScreenshotProvider {
    /// Timeout for page load in seconds
    timeout_seconds: u64,
    /// Viewport width
    viewport_width: u32,
    /// Viewport height
    viewport_height: u32,
    /// How the capture's proxy resolves names. The system resolver, except
    /// in tests that need a name to answer with a chosen address.
    lookup: Lookup,
    /// Extra Chromium switches. Empty outside tests.
    extra_chrome_args: Vec<String>,
}

impl LocalScreenshotProvider {
    /// Create a new local screenshot provider with default settings
    pub fn new() -> Self {
        Self {
            timeout_seconds: 30,
            viewport_width: 1920,
            viewport_height: 1080,
            lookup: system_lookup(),
            extra_chrome_args: Vec::new(),
        }
    }

    /// Create a new local screenshot provider with custom settings
    pub fn with_config(timeout_seconds: u64, viewport_width: u32, viewport_height: u32) -> Self {
        Self {
            timeout_seconds,
            viewport_width,
            viewport_height,
            lookup: system_lookup(),
            extra_chrome_args: Vec::new(),
        }
    }
}

impl Default for LocalScreenshotProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ScreenshotProvider for LocalScreenshotProvider {
    async fn capture_screenshot(&self, url: &str) -> ScreenshotResult<Vec<u8>> {
        debug!(
            "Capturing screenshot of {} using local headless Chrome",
            url
        );

        // Validate URL
        if url::Url::parse(url).is_err() {
            return Err(ScreenshotError::InvalidUrl(format!("Invalid URL: {}", url)));
        }
        // What the captured page may request: its own address and public ones.
        let policy = RequestPolicy::for_target(url)?;
        // The browser's only route out. It checks the address each connection
        // is actually made to, which the request filter below cannot see.
        let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let proxy = PinningProxy::start(policy.clone(), self.lookup.clone(), refused.clone())
            .await
            .map_err(|error| {
                ScreenshotError::CaptureFailed(format!(
                    "Failed to start the connection proxy for the capture of {url}: {error}"
                ))
            })?;

        // Hold the launch lock for the whole capture (not just the launch),
        // and inside the blocking task: a caller's timeout drops this future
        // but cannot stop the blocking Chrome work, so a lock held here would
        // be released while that Chrome still runs and let a retry start a
        // second browser beside it. The browser is owned by the closure, so it
        // is shut down exactly when the lock is released.
        let browser = run_blocking_holding_lock(CHROME_LAUNCH_LOCK.clone(), {
            let timeout = self.timeout_seconds;
            let width = self.viewport_width;
            let height = self.viewport_height;
            let url = url.to_string();
            let policy = policy.clone();
            let extra_args = self.extra_chrome_args.clone();

            move || -> ScreenshotResult<Vec<u8>> {
                // Owned here so the proxy outlives the browser: a caller's
                // timeout drops the future, not this closure.
                let proxy = proxy;
                let proxy_server = proxy.proxy_server();
                // Downloads Chromium on first use. Failing here means it
                // could not be installed — reported once by the latch.
                let chrome_path = chromium_executable().inspect_err(|e| {
                    report_chrome_unavailable(&CHROME_UNAVAILABLE, &e.to_string());
                })?;

                // Launch browser, with Chromium's own sandbox where the host
                // allows it. Failing here means Chrome (an optional
                // dependency) is missing or broken on this host — reported
                // once by the latch, and returned to the caller.
                let browser = launch_chrome(
                    chrome_path,
                    Duration::from_secs(timeout),
                    Some((width, height)),
                    Some(&proxy_server),
                    &extra_args,
                )
                .map_err(|error| {
                    report_chrome_unavailable(&CHROME_UNAVAILABLE, &error.to_string());
                    ScreenshotError::ChromeError(format!("Failed to launch browser: {error}"))
                })?;

                report_chrome_available(&CHROME_UNAVAILABLE);
                debug!("Browser launched successfully");

                let tab = browser.new_tab().map_err(|e| {
                    warn!("Failed to create new Chrome tab for screenshot of {}: {}", url, e);
                    ScreenshotError::ChromeError(format!("Failed to create tab: {}", e))
                })?;

                // The page is the deployed app's code: it may only reach its
                // own address and public addresses, whatever it embeds or
                // redirects to. Installed before the first navigation.
                let blocked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                restrict_page_requests(&tab, policy, blocked.clone()).map_err(|error| {
                    warn!("Not capturing {}: {}", url, error);
                    ScreenshotError::ChromeError(error.to_string())
                })?;

                // Disable all CSS animations/transitions before navigation so they
                // don't block the page load event or networkAlmostIdle lifecycle event.
                let disable_animations_css = r#"
                    (function() {
                        const style = document.createElement('style');
                        style.textContent = '*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; scroll-behavior: auto !important; }';
                        (document.head || document.documentElement).appendChild(style);
                    })()
                "#;
                // Inject into every new document via Page.addScriptToEvaluateOnNewDocument
                tab.evaluate(disable_animations_css, false).ok();

                // The target is the user's deployed app; it being unreachable
                // is the app's state, not a Temps fault.
                tab.navigate_to(&url).map_err(|e| {
                    warn!("Failed to navigate to {} for screenshot: {}", url, e);
                    ScreenshotError::ChromeError(format!("Failed to navigate: {}", e))
                })?;

                // Wait for page to be ready using DOM readyState polling instead of
                // wait_until_navigated(). The latter waits for `networkAlmostIdle`
                // which can time out on pages with continuous network activity
                // (animations loading assets, analytics, WebSockets, etc.).
                let wait_timeout = Duration::from_secs(timeout);
                let poll_interval = Duration::from_millis(250);
                let start = std::time::Instant::now();
                loop {
                    if start.elapsed() > wait_timeout {
                        debug!("Page readyState wait timed out after {:?}, proceeding with screenshot anyway", wait_timeout);
                        break;
                    }
                    match tab.evaluate("document.readyState", false) {
                        Ok(result) => {
                            if let Some(value) = result.value {
                                let state = value.as_str().unwrap_or("");
                                if state == "complete" || state == "interactive" {
                                    debug!("Page readyState is '{}', proceeding", state);
                                    break;
                                }
                            }
                        }
                        Err(_) => {
                            // Tab may not be ready yet, keep polling
                        }
                    }
                    std::thread::sleep(poll_interval);
                }

                // Brief extra wait for rendering to settle after DOM is ready
                std::thread::sleep(Duration::from_secs(2));

                // Re-inject animation disabler in case the page scripts re-enabled them
                tab.evaluate(disable_animations_css, false).ok();

                let screenshot_data = tab
                    .capture_screenshot(
                        headless_chrome::protocol::cdp::Page::CaptureScreenshotFormatOption::Png,
                        None, // Quality (only for JPEG)
                        None, // Clip region
                        true, // Capture beyond viewport (full page)
                    )
                    .map_err(|e| {
                        warn!("Failed to capture screenshot of {}: {}", url, e);
                        ScreenshotError::ChromeError(format!("Screenshot capture failed: {}", e))
                    })?;

                info!(
                    "Successfully captured screenshot of {} ({} bytes, {} requests blocked, {} connections refused)",
                    url,
                    screenshot_data.len(),
                    blocked.load(Ordering::Relaxed),
                    refused.load(Ordering::Relaxed)
                );
                // Shut the browser down before its proxy.
                drop(tab);
                drop(browser);
                drop(proxy);
                Ok(screenshot_data)
            }
        })
        .await
        .map_err(|e| {
            error!("Screenshot task panicked: {}", e);
            ScreenshotError::CaptureFailed(format!("Task execution failed: {}", e))
        })??;

        Ok(browser)
    }

    fn provider_name(&self) -> &'static str {
        "local-headless-chrome"
    }

    async fn check_availability(&self) -> ScreenshotResult<()> {
        // A launch already known to be failing still holds the lock: answer
        // with its reason now, before any install wait, as the probe would.
        if let Some(reason) =
            known_failure_behind_held_lock(&CHROME_LAUNCH_LOCK, &CHROME_UNAVAILABLE)
        {
            return Err(ScreenshotError::ChromeError(still_running_message(&reason)));
        }
        // Installing is its own step with its own wait: a first-use download
        // takes longer than a launch, and the launch timeout below would
        // otherwise blame missing shared libraries for it.
        let chrome_path = wait_for_install(
            chromium_executable,
            &CHROME_UNAVAILABLE,
            CHROME_INSTALL_WAIT,
        )
        .await?;
        probe_chrome_launch(
            CHROME_LAUNCH_LOCK.clone(),
            &CHROME_UNAVAILABLE,
            CHROME_PROBE_TIMEOUT,
            move || {
                launch_chrome(chrome_path, Duration::from_secs(5), None, None, &[])
                    .map(|_| ())
                    .map_err(|error| format!("Failed to launch Chrome browser: {error}"))
            },
        )
        .await
    }
}

/// How long an availability probe waits for its own Chrome launch to report,
/// and, separately, for a launch or capture already holding the launch lock.
const CHROME_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an availability check waits for Chromium to be installed before
/// answering that it is still downloading. The download carries on in the
/// background, bounded by the installer's own timeouts.
const CHROME_INSTALL_WAIT: Duration = Duration::from_secs(60);

/// Run `install` on a blocking thread and wait up to `wait` for it.
///
/// An install that takes longer keeps running (a blocking thread cannot be
/// cancelled), and the caller is told it is still downloading, which is what
/// it is doing, not that Chrome is broken. An install that fails is
/// recorded in `status` as Chrome being unavailable, like a failed launch.
async fn wait_for_install<F>(
    install: F,
    status: &'static ChromeStatus,
    wait: Duration,
) -> ScreenshotResult<Option<PathBuf>>
where
    F: FnOnce() -> ScreenshotResult<Option<PathBuf>> + Send + 'static,
{
    match tokio::time::timeout(wait, tokio::task::spawn_blocking(install)).await {
        Ok(Ok(Ok(path))) => Ok(path),
        Ok(Ok(Err(error))) => {
            report_chrome_unavailable(status, &error.to_string());
            Err(error)
        }
        Ok(Err(join_error)) => Err(ScreenshotError::ChromeError(format!(
            "Chromium {CHROMIUM_REVISION} install task failed: {join_error}"
        ))),
        Err(_) => Err(ScreenshotError::ChromeError(still_downloading_message(
            wait,
        ))),
    }
}

/// The answer while the first-use Chromium download is still running.
fn still_downloading_message(waited: Duration) -> String {
    format!(
        "Chromium {CHROMIUM_REVISION} for local screenshots is still downloading after {}s \
         (about 150 MB, fetched once per server). The download continues in the background; \
         screenshots work once it finishes.",
        waited.as_secs()
    )
}

/// Whether a background install from [`start_chromium_install`] is running.
static BACKGROUND_INSTALL_RUNNING: AtomicBool = AtomicBool::new(false);

/// Clears [`BACKGROUND_INSTALL_RUNNING`] however the install ends.
struct BackgroundInstallRunning;

impl Drop for BackgroundInstallRunning {
    fn drop(&mut self) {
        BACKGROUND_INSTALL_RUNNING.store(false, Ordering::Release);
    }
}

/// Download Chromium in the background, so the first screenshot after local
/// screenshots are switched on does not wait for it. Does nothing while an
/// earlier background install is still running, or once Chromium is
/// installed (the install then only checks that the executable exists).
/// Must be called from within a Tokio runtime.
pub(crate) fn start_chromium_install() {
    if BACKGROUND_INSTALL_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::task::spawn_blocking(|| {
        let _running = BackgroundInstallRunning;
        match chromium_executable() {
            Ok(Some(path)) => info!(
                path = %path.display(),
                "Chromium for local screenshots is installed"
            ),
            Ok(None) => debug!(
                "No Chromium snapshot for this platform; local screenshots use an installed Chrome"
            ),
            Err(error) => {
                report_chrome_unavailable(&CHROME_UNAVAILABLE, &error.to_string());
            }
        }
    });
}

/// Check that `launch` can start Chrome, holding `lock` while it runs.
///
/// Every wait is bounded, so a caller (an HTTP request, a deployment job)
/// always gets an answer within about twice `timeout`:
///
/// - The launch lock is held by a launch or capture already in progress.
///   When Chrome is already known to be failing, its recorded reason is
///   returned at once: that holder is most likely a launch that will never
///   finish (an installed Chrome missing shared libraries can block before
///   printing its DevTools address), and queueing behind it is what kept a
///   screenshot request open indefinitely. Otherwise the probe waits up to
///   `timeout` for the lock; a holder that keeps it longer is a capture still
///   running, which means Chrome launches, so the probe does not start a
///   second browser beside it.
/// - The probe's own launch runs on a blocking thread that cannot be
///   cancelled. The owned guard is handed to a detached supervisor that
///   releases it only once that launch truly finishes, and the probe waits
///   `timeout` for the supervisor's report, not for the launch itself.
async fn probe_chrome_launch<F>(
    lock: Arc<AsyncMutex<()>>,
    status: &'static ChromeStatus,
    timeout: Duration,
    launch: F,
) -> ScreenshotResult<()>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    let launch_guard = match lock.clone().try_lock_owned() {
        Ok(guard) => guard,
        Err(_) => {
            if let Some(reason) = status.failure_reason() {
                return Err(ScreenshotError::ChromeError(still_running_message(&reason)));
            }
            match tokio::time::timeout(timeout, lock.lock_owned()).await {
                Ok(guard) => guard,
                Err(_) => {
                    if let Some(reason) = status.failure_reason() {
                        return Err(ScreenshotError::ChromeError(still_running_message(&reason)));
                    }
                    debug!(
                        "Chrome is in use by a capture that has run for over {}s; \
                         treating it as available",
                        timeout.as_secs()
                    );
                    return Ok(());
                }
            }
        }
    };

    let handle = tokio::task::spawn_blocking(launch);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let outcome = handle.await;
        // A launch that worked is recorded before the lock is released: once
        // it is, another caller may record a newer failure, which a late
        // "available" here would otherwise erase.
        if matches!(outcome, Ok(Ok(()))) {
            report_chrome_available(status);
        }
        drop(launch_guard);
        let _ = done_tx.send(outcome);
    });

    // Bounded so a host where Chrome cannot start still gets an answer.
    let check_result = tokio::time::timeout(timeout, done_rx).await;

    let reason = match check_result {
        Ok(Ok(Ok(Ok(())))) => {
            // Already recorded by the supervisor, under the launch lock.
            debug!("Chrome browser is available");
            return Ok(());
        }
        Ok(Ok(Ok(Err(e)))) => e,
        Ok(Ok(Err(e))) => format!("Chrome availability check task failed: {}", e),
        Ok(Err(_)) => "Chrome availability check task failed: supervisor task dropped before \
             reporting an outcome"
            .to_string(),
        Err(_) => format!(
            "Chrome availability check timed out after {} seconds; Chrome is most likely \
             installed but missing shared libraries (check `ldd <chrome-binary> | grep \
             'not found'`)",
            timeout.as_secs()
        ),
    };

    let message = format!(
        "{}. To fix: install Chrome's runtime dependencies (on Debian/Ubuntu: \
         `apt-get install -y chromium` or `apt-get install -y libnss3 libnspr4 libatk1.0-0 \
         libatk-bridge2.0-0 libcups2 libatspi2.0-0 libxcomposite1 libxdamage1 libxfixes3 \
         libxrandr2 libgbm1 libxkbcommon0 libpango-1.0-0 libcairo2 libasound2t64`), or switch \
         to a remote screenshot provider in Settings.",
        reason
    );
    report_chrome_unavailable(status, &message);
    Err(ScreenshotError::ChromeError(message))
}

/// The recorded failure when a launch or capture holds `lock` and Chrome is
/// already known to be failing; `None` when the lock is free or nothing has
/// failed. See [`probe_chrome_launch`] for why that holder is not waited for.
fn known_failure_behind_held_lock(lock: &AsyncMutex<()>, status: &ChromeStatus) -> Option<String> {
    if lock.try_lock().is_ok() {
        return None;
    }
    status.failure_reason()
}

/// The answer given while an earlier launch that already failed its check
/// still holds the launch lock.
fn still_running_message(reason: &str) -> String {
    format!(
        "{} (an earlier Chrome launch on this server is still running and has not finished; \
         no new launch was attempted)",
        reason
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_download_still_running_is_reported_as_downloading_not_as_broken_chrome() {
        static STATUS: ChromeStatus = ChromeStatus::new();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let error = wait_for_install(
            move || {
                // Stands in for a download that outlasts the wait.
                let _ = finished.recv();
                Ok(Some(PathBuf::from("/chromium")))
            },
            &STATUS,
            Duration::from_millis(20),
        )
        .await
        .expect_err("the install has not finished");
        finish.send(()).expect("install thread waiting");

        let message = error.to_string();
        assert!(message.contains("still downloading"), "{message}");
        assert!(!message.contains("shared libraries"), "{message}");
        assert_eq!(
            STATUS.failure_reason(),
            None,
            "a download in progress is not Chrome failing"
        );
    }

    #[tokio::test]
    async fn an_install_that_finishes_in_time_hands_over_its_path() {
        static STATUS: ChromeStatus = ChromeStatus::new();
        let path = wait_for_install(
            || Ok(Some(PathBuf::from("/chromium"))),
            &STATUS,
            Duration::from_secs(5),
        )
        .await
        .expect("installed");
        assert_eq!(path, Some(PathBuf::from("/chromium")));
    }

    #[tokio::test]
    async fn a_failed_install_is_returned_and_recorded_as_chrome_unavailable() {
        static STATUS: ChromeStatus = ChromeStatus::new();
        let error = wait_for_install(
            || {
                Err(ScreenshotError::ChromeInstall {
                    revision: CHROMIUM_REVISION.to_string(),
                    path: "/data/headless-chrome".to_string(),
                    reason: "disk full".to_string(),
                })
            },
            &STATUS,
            Duration::from_secs(5),
        )
        .await
        .expect_err("the install failed");
        assert!(error.to_string().contains("disk full"), "{error}");
        assert!(STATUS
            .failure_reason()
            .is_some_and(|reason| reason.contains("disk full")));
    }

    #[test]
    fn a_free_loopback_port_can_be_bound_straight_away() {
        let port = free_loopback_port().expect("a loopback port is free");
        assert_ne!(port, 0);
        std::net::TcpListener::bind(("127.0.0.1", port)).expect("the port is free to bind");
    }

    #[test]
    fn launch_and_filter_failures_say_which_step_failed() {
        let options = ChromeLaunchError::InvalidOptions {
            reason: "bad path".into(),
        };
        assert_eq!(
            options.to_string(),
            "failed to build launch options: bad path"
        );
        let launch = ChromeLaunchError::LaunchFailed {
            sandboxed: true,
            reason: "no usable sandbox".into(),
        };
        assert_eq!(
            launch.to_string(),
            "failed to launch browser: no usable sandbox"
        );
        assert!(matches!(
            launch,
            ChromeLaunchError::LaunchFailed {
                sandboxed: true,
                ..
            }
        ));
        let install = RequestFilterError::InstallHandler {
            reason: "tab closed".into(),
        };
        assert_eq!(
            install.to_string(),
            "failed to install the request filter: tab closed"
        );
        let enable = RequestFilterError::EnableFetch {
            reason: "tab closed".into(),
        };
        assert_eq!(
            enable.to_string(),
            "failed to enable request filtering: tab closed"
        );
    }

    #[tokio::test]
    async fn lock_outlives_a_timed_out_caller_until_the_blocking_work_ends() {
        let lock = Arc::new(AsyncMutex::new(()));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        // The caller gives up long before the blocking work finishes.
        let gave_up = tokio::time::timeout(
            Duration::from_millis(50),
            run_blocking_holding_lock(lock.clone(), move || {
                let _ = release_rx.recv();
            }),
        )
        .await;
        assert!(gave_up.is_err(), "the caller should have timed out");

        // The work is still running, so a retry must not get the lock.
        assert!(
            lock.try_lock().is_err(),
            "the lock was released while the blocking work still ran"
        );

        release_tx.send(()).expect("release the blocking work");
        let reacquired = tokio::time::timeout(Duration::from_secs(5), lock.lock()).await;
        assert!(
            reacquired.is_ok(),
            "the lock must be released once the blocking work ends"
        );
    }

    /// #1383: a Chrome launch that never returns (an installed Chrome
    /// missing shared libraries can block before printing its DevTools URL)
    /// keeps the launch lock. A later probe must report the failure already
    /// observed instead of queueing behind it, or the request that asked
    /// for a screenshot never gets a response.
    #[tokio::test]
    async fn a_probe_behind_a_stuck_launch_reports_the_known_failure_promptly() {
        let stuck_launch = CHROME_LAUNCH_LOCK.clone().lock_owned().await;
        report_chrome_unavailable(
            &CHROME_UNAVAILABLE,
            "Chrome availability check timed out after 10 seconds",
        );

        let probe = tokio::time::timeout(
            Duration::from_secs(3),
            LocalScreenshotProvider::new().check_availability(),
        )
        .await;
        drop(stuck_launch);

        let error = probe
            .expect("the probe must not wait for a launch that is not finishing")
            .expect_err("Chrome is known to be failing");
        let message = error.to_string();
        assert!(message.contains("timed out after 10 seconds"), "{message}");
        assert!(message.contains("still running"), "{message}");
    }

    /// A launch that never returns, released only when the test says so.
    fn stuck_launch() -> (
        impl FnOnce() -> Result<(), String> + Send + 'static,
        std::sync::mpsc::Sender<()>,
    ) {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let launch = move || {
            let _ = release_rx.recv();
            Err("released by the test".to_string())
        };
        (launch, release_tx)
    }

    #[tokio::test]
    async fn a_launch_that_never_returns_is_reported_and_blocks_no_later_probe() {
        let lock = Arc::new(AsyncMutex::new(()));
        let status: &'static ChromeStatus = Box::leak(Box::new(ChromeStatus::new()));
        let timeout = Duration::from_millis(200);
        let (launch, release) = stuck_launch();

        let first = probe_chrome_launch(lock.clone(), status, timeout, launch)
            .await
            .expect_err("a launch that does not report in time is a failure");
        assert!(
            first.to_string().contains("timed out after 0 seconds"),
            "{first}"
        );
        assert!(status.is_failing());

        // The stuck launch still holds the lock: the next probe answers at
        // once, with the recorded reason, and launches nothing.
        let launched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = std::time::Instant::now();
        let second = probe_chrome_launch(lock.clone(), status, Duration::from_secs(30), {
            let launched = launched.clone();
            move || {
                launched.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .expect_err("Chrome is known to be failing");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(second.to_string().contains("still running"), "{second}");
        assert!(second.to_string().contains("timed out"), "{second}");
        assert!(!launched.load(std::sync::atomic::Ordering::SeqCst));

        release.send(()).expect("release the stuck launch");
    }

    #[tokio::test]
    async fn a_busy_browser_that_is_not_failing_is_waited_for_then_probed() {
        let lock = Arc::new(AsyncMutex::new(()));
        let status: &'static ChromeStatus = Box::leak(Box::new(ChromeStatus::new()));
        let capture = lock.clone().lock_owned().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(capture);
        });

        let result = probe_chrome_launch(lock, status, Duration::from_secs(5), || Ok(())).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(!status.is_failing());
    }

    #[tokio::test]
    async fn a_long_capture_is_not_mistaken_for_a_broken_browser() {
        let lock = Arc::new(AsyncMutex::new(()));
        let status: &'static ChromeStatus = Box::leak(Box::new(ChromeStatus::new()));
        let _capture = lock.clone().lock_owned().await;
        let launched = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let result = probe_chrome_launch(lock, status, Duration::from_millis(100), {
            let launched = launched.clone();
            move || {
                launched.store(true, std::sync::atomic::Ordering::SeqCst);
                Err("must not run".to_string())
            }
        })
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(!launched.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_failed_launch_names_the_reason_and_a_later_success_clears_it() {
        let lock = Arc::new(AsyncMutex::new(()));
        let status: &'static ChromeStatus = Box::leak(Box::new(ChromeStatus::new()));
        let error = probe_chrome_launch(lock.clone(), status, Duration::from_secs(5), || {
            Err("Failed to launch Chrome browser: libnss3.so missing".to_string())
        })
        .await
        .expect_err("launch failed");
        assert!(error.to_string().contains("libnss3.so missing"), "{error}");
        assert!(status
            .failure_reason()
            .is_some_and(|reason| reason.contains("libnss3.so missing")));

        probe_chrome_launch(lock, status, Duration::from_secs(5), || Ok(()))
            .await
            .expect("Chrome launches again");
        assert_eq!(status.failure_reason(), None);
    }

    #[test]
    fn missing_chrome_is_reported_once_until_it_becomes_available() {
        let latch = ChromeStatus::new();

        assert_eq!(
            report_chrome_unavailable(&latch, "no chrome binary"),
            FailureLog::Started
        );
        // Every later probe or deployment screenshot stays quiet.
        for _ in 0..10 {
            assert!(!report_chrome_unavailable(&latch, "no chrome binary").should_log());
        }
        report_chrome_available(&latch);
        assert!(!latch.is_failing());
        assert_eq!(latch.failure_reason(), None);
        // Breaking again (e.g. a package removed) is a new transition.
        assert_eq!(
            report_chrome_unavailable(&latch, "no chrome binary"),
            FailureLog::Started
        );
    }

    // Concurrent real-Chrome-launch tests used to race on the shared cached
    // Chromium download and need their own lock. That's now handled by
    // CHROME_LAUNCH_LOCK inside LocalScreenshotProvider itself (production
    // callers can race on it too, not just tests), so these tests no longer
    // need to serialize themselves.

    /// Returns `false` (and prints why) when this machine cannot launch Chrome
    /// at all, so a browser-dependent test can skip instead of failing.
    ///
    /// `chromium_installer` downloads a Chromium build on first use. On CI
    /// that download is an unauthenticated request to a third-party host and
    /// intermittently comes back `403`, which failed the whole unit test job. Chrome being unavailable is an environment fact, not a
    /// regression in this crate — the same reason Docker-dependent tests in
    /// this repository skip gracefully rather than being marked `#[ignore]`.
    ///
    /// This deliberately only tolerates *launch* failures. Once a browser
    /// starts, every capture assertion below is still enforced.
    async fn chrome_available(provider: &LocalScreenshotProvider) -> bool {
        match provider.check_availability().await {
            Ok(()) => true,
            Err(e) => {
                println!("Chrome browser not available, skipping test: {e}");
                false
            }
        }
    }

    #[tokio::test]
    async fn test_local_provider_creation() {
        let provider = LocalScreenshotProvider::new();
        assert_eq!(provider.provider_name(), "local-headless-chrome");
        assert_eq!(provider.viewport_width, 1920);
        assert_eq!(provider.viewport_height, 1080);
    }

    #[tokio::test]
    async fn test_local_provider_with_config() {
        let provider = LocalScreenshotProvider::with_config(60, 1024, 768);
        assert_eq!(provider.timeout_seconds, 60);
        assert_eq!(provider.viewport_width, 1024);
        assert_eq!(provider.viewport_height, 768);
    }

    #[tokio::test]
    async fn test_invalid_url() {
        let provider = LocalScreenshotProvider::new();
        let result = provider.capture_screenshot("not-a-valid-url").await;
        assert!(result.is_err());
        match result {
            Err(ScreenshotError::InvalidUrl(_)) => (),
            _ => panic!("Expected InvalidUrl error"),
        }
    }

    /// A page that embeds resources on other local addresses is captured,
    /// and none of those requests is made. Needs a launchable Chromium and
    /// skips without one.
    #[tokio::test]
    async fn a_captured_page_cannot_reach_other_local_addresses() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let provider = LocalScreenshotProvider::with_config(15, 800, 600);
        if !chrome_available(&provider).await {
            return;
        }

        async fn serve(body: String) -> (u16, Arc<AtomicUsize>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test server");
            let port = listener.local_addr().expect("local addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let mut buffer = [0u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });
            (port, hits)
        }

        let (other_port, other_hits) = serve("other".to_string()).await;
        let (page_port, page_hits) = serve(format!(
            "<html><body><h1>page</h1>\
             <img src=\"http://localhost:{other_port}/by-name\">\
             <img src=\"http://127.0.0.1:{other_port}/by-address\">\
             </body></html>"
        ))
        .await;

        let png = provider
            .capture_screenshot(&format!("http://127.0.0.1:{page_port}/"))
            .await
            .expect("the page itself is captured");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        assert!(page_hits.load(Ordering::SeqCst) >= 1, "the page was loaded");
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            0,
            "resources on other local addresses must not be requested"
        );
    }

    /// DNS rebinding with a real browser. Chromium's own resolver is told that
    /// `rebind.example.net` is 127.0.0.1, so a browser that connected by
    /// itself would reach the internal server. The page's request has to go
    /// through the capture's proxy, which judges the address it would dial
    /// and refuses. Needs a launchable Chromium and skips without one.
    #[tokio::test]
    async fn a_name_chromium_resolves_to_loopback_is_not_reached() {
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let probe = LocalScreenshotProvider::with_config(15, 800, 600);
        if !chrome_available(&probe).await {
            return;
        }

        async fn serve(body: String) -> (u16, Arc<AtomicUsize>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test server");
            let port = listener.local_addr().expect("local addr").port();
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let mut buffer = [0u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                }
            });
            (port, hits)
        }

        let (internal_port, internal_hits) = serve("internal".to_string()).await;
        let (page_port, page_hits) = serve(format!(
            "<html><body><h1>page</h1>\
             <img src=\"http://rebind.example.net:{internal_port}/secret\">\
             </body></html>"
        ))
        .await;

        let mut provider = LocalScreenshotProvider::with_config(15, 800, 600);
        provider.extra_chrome_args =
            vec!["--host-resolver-rules=MAP rebind.example.net 127.0.0.1".to_string()];
        // What the proxy's own lookup answers: the same internal address.
        provider.lookup = Arc::new(|_host: String, port: u16| {
            Box::pin(async move { Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))]) })
        });

        let png = provider
            .capture_screenshot(&format!("http://127.0.0.1:{page_port}/"))
            .await
            .expect("the page itself is captured");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        assert!(page_hits.load(Ordering::SeqCst) >= 1, "the page was loaded");
        assert_eq!(
            internal_hits.load(Ordering::SeqCst),
            0,
            "the browser must not connect to an address its own lookup returned"
        );
    }

    #[tokio::test]
    async fn test_capture_screenshot_example_com() {
        use std::fs;

        let provider = LocalScreenshotProvider::new();
        if !chrome_available(&provider).await {
            return;
        }
        let result = provider.capture_screenshot("https://example.com").await;

        match result {
            Ok(screenshot_data) => {
                // Save to temp directory for inspection
                let output_path = std::env::temp_dir().join("test_screenshot_example_com.png");
                fs::write(&output_path, &screenshot_data).expect("Failed to write screenshot");

                println!("✅ Screenshot saved to: {}", output_path.display());
                println!("📊 Screenshot size: {} bytes", screenshot_data.len());

                // Verify it's a valid PNG
                assert!(screenshot_data.len() > 100, "Screenshot data too small");
                assert_eq!(
                    &screenshot_data[0..8],
                    b"\x89PNG\r\n\x1a\n",
                    "Not a valid PNG file"
                );
            }
            Err(e) => {
                panic!("Failed to capture screenshot: {}", e);
            }
        }
    }

    #[tokio::test]
    async fn test_capture_screenshot_github() {
        use std::fs;

        let provider = LocalScreenshotProvider::with_config(30, 1920, 1080);
        if !chrome_available(&provider).await {
            return;
        }
        let result = provider.capture_screenshot("https://github.com").await;

        match result {
            Ok(screenshot_data) => {
                // Save to temp directory for inspection
                let output_path = std::env::temp_dir().join("test_screenshot_github.png");
                fs::write(&output_path, &screenshot_data).expect("Failed to write screenshot");

                println!("✅ Screenshot saved to: {}", output_path.display());
                println!("📊 Screenshot size: {} bytes", screenshot_data.len());

                // Verify it's a valid PNG
                assert!(
                    screenshot_data.len() > 1000,
                    "Screenshot data seems too small for a complex page"
                );
                assert_eq!(
                    &screenshot_data[0..8],
                    b"\x89PNG\r\n\x1a\n",
                    "Not a valid PNG file"
                );
            }
            Err(e) => {
                panic!("Failed to capture screenshot: {}", e);
            }
        }
    }

    #[tokio::test]
    async fn test_capture_screenshot_mobile_viewport() {
        use std::fs;

        // Test with mobile viewport dimensions
        let provider = LocalScreenshotProvider::with_config(30, 375, 812); // iPhone X dimensions
        if !chrome_available(&provider).await {
            return;
        }
        let result = provider.capture_screenshot("https://example.com").await;

        match result {
            Ok(screenshot_data) => {
                // Save to temp directory for inspection
                let output_path = std::env::temp_dir().join("test_screenshot_mobile.png");
                fs::write(&output_path, &screenshot_data).expect("Failed to write screenshot");

                println!("✅ Mobile screenshot saved to: {}", output_path.display());
                println!("📊 Screenshot size: {} bytes", screenshot_data.len());

                // Verify it's a valid PNG
                assert!(screenshot_data.len() > 100, "Screenshot data too small");
                assert_eq!(
                    &screenshot_data[0..8],
                    b"\x89PNG\r\n\x1a\n",
                    "Not a valid PNG file"
                );
            }
            Err(e) => {
                panic!("Failed to capture mobile screenshot: {}", e);
            }
        }
    }
}
