// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How long the settings in memory may be used while the database cannot
//! confirm them.
//!
//! The proxy reads settings for every request, so what happens here during a
//! database outage is what happens to every application. Three situations are
//! kept apart:
//!
//! - **The listener is down and the database answers.** Hearing nothing says
//!   nothing about the settings, so the row is read again every
//!   [`SETTINGS_CACHE_TTL`], and right after every attempt to reconnect. A
//!   change is missed for at most that interval plus the
//!   [`SETTINGS_CACHE_TTL`] one such read may take.
//! - **The database cannot be read.** Either it is down, and nobody can change
//!   anything, or only this process is cut off from it, and somebody else can.
//!   The two cannot be told apart from here. The last known settings keep
//!   being served, for at most [`UNCONFIRMED_SETTINGS_LIMIT`].
//! - **A change was announced and the new row has not been read.** The old
//!   settings are known to be wrong, so they are served for at most
//!   [`REPLACED_SETTINGS_LIMIT`], the delay a change may already have when its
//!   notification is lost.
//!
//! Past its limit a snapshot is not used: [`ConfigService::settings`] fails
//! and the proxy answers 503.
//!
//! What a request is decided on and protects something is the instance's IP
//! block list and rate limits, connection limits, trusted proxy ranges, the
//! hosts that must not reach the console, security headers and the preview
//! gateway's switch. None of them has a stricter value to fall back to short
//! of refusing every visitor, so they share that limit. A project's own IP
//! rules, sign-in and password are not settings.
//!
//! Insecure TLS and the trusted private networks do have one: verify every
//! certificate and refuse private networks. They fail closed much sooner: when
//! a change is announced, when the listener cannot reconnect, and, in case its
//! connection died without an error, [`UNCONFIRMED_OUTBOUND_LIMIT`] after the
//! last read, until the row is read again.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::{ConfigService, ConfigServiceError, SettingsCacheState, SETTINGS_CACHE_TTL};
use crate::AppSettings;

/// How long settings are served without the database confirming them: a
/// compromise. Longer keeps applications up through longer outages; shorter
/// bounds how long a proxy that alone is cut off from the database enforces
/// settings somebody tightened elsewhere.
pub(super) const UNCONFIRMED_SETTINGS_LIMIT: Duration = Duration::from_secs(60 * 60);

/// How long the exceptions for outbound connections outlive the last read of
/// the row. The same bound the route table and the console's allow list put on
/// what a silently dead listener can hide.
pub(super) const UNCONFIRMED_OUTBOUND_LIMIT: Duration = Duration::from_secs(60);

/// How long settings are served after a change to them was announced, while
/// the new ones are being read.
pub(super) const REPLACED_SETTINGS_LIMIT: Duration = SETTINGS_CACHE_TTL;

/// The longest a request waits for a reload, counted from when the reload
/// started, so the several reads one request does share it.
pub(super) const SETTINGS_REQUEST_WAIT: Duration = Duration::from_millis(500);

/// After a failed reload, how long before a request starts another.
const SETTINGS_RELOAD_RETRY: Duration = Duration::from_secs(1);

/// The longest one reload may take. As long as waiting for a pooled
/// connection may take, so it only ends a query that will not answer (a
/// connection whose other end is gone), which would otherwise hold
/// `settings_refresh`, and with it every later reload, for ever.
const SETTINGS_RELOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// A cached settings row, when it was read, and what has been heard since.
pub(super) struct CachedSettings {
    pub(super) settings: Arc<AppSettings>,
    pub(super) fetched_at: Instant,
    /// A notification may have been missed since the read.
    unconfirmed: bool,
    /// When a change to the row was first announced.
    replaced_at: Option<Instant>,
}

impl CachedSettings {
    pub(super) fn read_now(settings: Arc<AppSettings>) -> Self {
        Self {
            settings,
            fetched_at: Instant::now(),
            unconfirmed: false,
            replaced_at: None,
        }
    }

    /// Usable without asking the database.
    pub(super) fn is_fresh(&self) -> bool {
        !self.unconfirmed
            && self.replaced_at.is_none()
            && self.fetched_at.elapsed() < SETTINGS_CACHE_TTL
    }

    /// Still the last known settings, as far as anybody said.
    pub(super) fn is_last_known(&self) -> bool {
        self.replaced_at.is_none() && self.fetched_at.elapsed() < UNCONFIRMED_SETTINGS_LIMIT
    }

    /// Why these settings may not be served when they cannot be reloaded.
    fn refusal(&self) -> Option<SettingsUnavailableReason> {
        if let Some(replaced_at) = self.replaced_at {
            let since = replaced_at.elapsed();
            if since >= REPLACED_SETTINGS_LIMIT {
                return Some(SettingsUnavailableReason::Replaced {
                    seconds_ago: since.as_secs(),
                });
            }
        }
        let age = self.fetched_at.elapsed();
        (age >= UNCONFIRMED_SETTINGS_LIMIT).then_some(SettingsUnavailableReason::TooOld {
            age_seconds: age.as_secs(),
        })
    }
}

/// Why the settings in memory, if any, cannot stand in for the stored ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsUnavailableReason {
    /// They have not been read since this process started.
    NeverRead,
    /// A change was announced and could not be read within
    /// [`REPLACED_SETTINGS_LIMIT`].
    Replaced { seconds_ago: u64 },
    /// They were last confirmed longer than [`UNCONFIRMED_SETTINGS_LIMIT`] ago.
    TooOld { age_seconds: u64 },
}

impl fmt::Display for SettingsUnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeverRead => write!(f, "they have not been read since this process started"),
            Self::Replaced { seconds_ago } => write!(
                f,
                "they were changed {seconds_ago}s ago and the change has not been read (the \
                 previous settings are used for at most {}s)",
                REPLACED_SETTINGS_LIMIT.as_secs()
            ),
            Self::TooOld { age_seconds } => write!(
                f,
                "they were last read {age_seconds}s ago (they are used for at most {}s without \
                 the database)",
                UNCONFIRMED_SETTINGS_LIMIT.as_secs()
            ),
        }
    }
}

/// The last reload of the settings row. Only the holder of
/// `settings_refresh` changes it.
#[derive(Clone, Copy)]
pub(super) enum SettingsReload {
    /// None yet, or the last one succeeded.
    Settled,
    /// Started then. Left behind when its caller gave up on it.
    Started(Instant),
    /// Failed then.
    Failed(Instant),
}

type CacheGuard<'a> = tokio::sync::RwLockWriteGuard<'a, SettingsCacheState>;

impl ConfigService {
    /// The application settings for a caller that must not wait, such as the
    /// proxy: shared rather than copied. A fresh snapshot costs a reference
    /// count, with no lock and no copy.
    ///
    /// Otherwise the row is reloaded in the background, by one task at a time,
    /// and a caller waits at most [`SETTINGS_REQUEST_WAIT`] for it. When the
    /// reload is slower or fails, the last known settings are returned within
    /// the limits in the module documentation, and an error past them.
    pub async fn settings(self: &Arc<Self>) -> Result<Arc<AppSettings>, ConfigServiceError> {
        if let Some(settings) = self.fresh_settings() {
            return Ok(settings);
        }
        match Arc::clone(&self.settings_refresh).try_lock_owned() {
            Ok(refresh) => {
                // Another caller may have finished reloading in between.
                if let Some(settings) = self.fresh_settings() {
                    return Ok(settings);
                }
                let last_reload = **self.settings_reload.load();
                if let SettingsReload::Failed(at) = last_reload {
                    if at.elapsed() < SETTINGS_RELOAD_RETRY {
                        return self.settings_without_reload();
                    }
                }
                self.set_reload(SettingsReload::Started(Instant::now()));
                let service = Arc::clone(self);
                tokio::spawn(async move {
                    let _refresh = refresh;
                    if let Err(error) = service.reload_settings().await {
                        debug!(%error, "Background settings reload failed");
                    }
                });
                // The database was not answering just now: do not make one
                // request per attempt wait to find out that it still is not.
                if !matches!(last_reload, SettingsReload::Settled) {
                    if let Ok(settings) = self.settings_without_reload() {
                        return Ok(settings);
                    }
                }
            }
            // Somebody is reloading. Only settings known to be outdated, or
            // none at all, are worth waiting for it.
            Err(_) => {
                if let Some(settings) = self.last_read_settings() {
                    return Ok(settings);
                }
            }
        }
        let started = match **self.settings_reload.load() {
            SettingsReload::Started(at) => at,
            SettingsReload::Settled | SettingsReload::Failed(_) => Instant::now(),
        };
        // The reload holds this lock until it is done.
        let _ = tokio::time::timeout_at(
            started + SETTINGS_REQUEST_WAIT,
            self.settings_refresh.lock(),
        )
        .await;
        match self.fresh_settings() {
            Some(settings) => Ok(settings),
            None => self.settings_without_reload(),
        }
    }

    /// The settings in memory, if their limit has not passed.
    fn settings_without_reload(&self) -> Result<Arc<AppSettings>, ConfigServiceError> {
        let snapshot = self.settings_snapshot.load();
        let Some(cached) = snapshot.as_ref() else {
            return Err(ConfigServiceError::SettingsUnavailable {
                reason: SettingsUnavailableReason::NeverRead,
            });
        };
        match cached.refusal() {
            None => Ok(Arc::clone(&cached.settings)),
            Some(reason) => Err(ConfigServiceError::SettingsUnavailable { reason }),
        }
    }

    fn set_reload(&self, reload: SettingsReload) {
        self.settings_reload.store(Arc::new(reload));
    }

    /// [`Self::load_settings`] within [`SETTINGS_RELOAD_TIMEOUT`], recording
    /// how it went. The caller holds `settings_refresh`.
    pub(super) async fn reload_settings(&self) -> Result<Arc<AppSettings>, ConfigServiceError> {
        let was_failing = matches!(**self.settings_reload.load(), SettingsReload::Failed(_));
        self.set_reload(SettingsReload::Started(Instant::now()));
        let loaded = tokio::time::timeout(SETTINGS_RELOAD_TIMEOUT, self.load_settings())
            .await
            .unwrap_or(Err(ConfigServiceError::SettingsReloadTimedOut {
                timeout_secs: SETTINGS_RELOAD_TIMEOUT.as_secs(),
            }));
        match &loaded {
            Ok(_) => {
                self.set_reload(SettingsReload::Settled);
                if was_failing {
                    info!("Settings read again after failed reloads");
                }
            }
            Err(error) => {
                self.set_reload(SettingsReload::Failed(Instant::now()));
                self.settings_reload_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
                if !was_failing {
                    warn!(
                        %error,
                        unconfirmed_limit_secs = UNCONFIRMED_SETTINGS_LIMIT.as_secs(),
                        "Could not reload the settings; using the last known ones until the \
                         database answers"
                    );
                }
            }
        }
        loaded
    }

    /// The settings as last read, without waiting: for a caller that cannot.
    /// `None` before the first read, past [`UNCONFIRMED_SETTINGS_LIMIT`], and
    /// from a change until something reads it.
    pub fn last_read_settings(&self) -> Option<Arc<AppSettings>> {
        self.settings_snapshot
            .load()
            .as_ref()
            .filter(|cached| cached.is_last_known())
            .map(|cached| Arc::clone(&cached.settings))
    }

    /// The cached snapshot, if it can be used without asking the database.
    pub(super) fn fresh_settings(&self) -> Option<Arc<AppSettings>> {
        self.settings_snapshot
            .load()
            .as_ref()
            .filter(|cached| cached.is_fresh())
            .map(|cached| Arc::clone(&cached.settings))
    }

    /// Record that the row no longer says what the snapshot says. A change
    /// announced while an earlier one is still unread does not restart the
    /// limit.
    pub(super) fn mark_settings_replaced(&self, _cache: &CacheGuard<'_>) {
        let Some(cached) = self.settings_snapshot.load_full() else {
            return;
        };
        self.settings_snapshot.store(Some(Arc::new(CachedSettings {
            settings: Arc::clone(&cached.settings),
            fetched_at: cached.fetched_at,
            unconfirmed: cached.unconfirmed,
            replaced_at: Some(cached.replaced_at.unwrap_or_else(Instant::now)),
        })));
    }

    /// The `settings_change` listener lost its connection: read the row, in
    /// case a change was announced while nobody listened. Until it is read the
    /// last known settings keep being served.
    pub(super) async fn confirm_settings_after_listener_gap(&self) {
        {
            // A read that started before the gap ended may have seen the row
            // as it was before a missed change: it must not be published.
            let mut cache = self.settings_cache.write().await;
            cache.generation = cache.generation.wrapping_add(1);
            if let Some(cached) = self.settings_snapshot.load_full() {
                self.settings_snapshot.store(Some(Arc::new(CachedSettings {
                    settings: Arc::clone(&cached.settings),
                    fetched_at: cached.fetched_at,
                    unconfirmed: true,
                    replaced_at: cached.replaced_at,
                })));
            }
        }
        let _refresh = self.settings_refresh.lock().await;
        if let Err(error) = self.reload_settings().await {
            warn!(%error, "Could not read the settings after the settings_change listener lost its connection");
            self.withdraw_outbound_exceptions().await;
        }
    }

    /// Fail closed for the settings that loosen outbound connections: verify
    /// every certificate and refuse private networks. The next successful read
    /// of the row publishes what it says again.
    ///
    /// The trusted proxy ranges are kept. Forgetting them does not fail
    /// closed: behind a load balancer every visitor would appear to come from
    /// its address, which IP allow lists may well allow and one rate limit
    /// would then be shared by everybody.
    pub(super) async fn withdraw_outbound_exceptions(&self) {
        let cache = self.settings_cache.write().await;
        withdraw_outbound_exceptions_under(&cache);
    }

    /// [`Self::withdraw_outbound_exceptions`], if the row was last read
    /// [`UNCONFIRMED_OUTBOUND_LIMIT`] ago.
    pub(super) async fn withdraw_unconfirmed_outbound_exceptions(&self) {
        // Under the guard, so a read that is being published counts.
        let cache = self.settings_cache.write().await;
        let confirmed = self
            .settings_snapshot
            .load()
            .as_ref()
            .is_some_and(|cached| cached.fetched_at.elapsed() < UNCONFIRMED_OUTBOUND_LIMIT);
        if !confirmed {
            withdraw_outbound_exceptions_under(&cache);
        }
    }

    /// Stop trusting the proxy ranges of settings that were changed, once those
    /// settings are no longer served ([`REPLACED_SETTINGS_LIMIT`]). Not
    /// earlier: a request answered with the previous settings has to be
    /// attributed to the same visitor as before.
    pub(super) async fn forget_replaced_proxy_ranges(&self) {
        let _cache = self.settings_cache.write().await;
        let replaced = self
            .settings_snapshot
            .load()
            .as_ref()
            .and_then(|cached| cached.refusal())
            .is_some_and(|reason| matches!(reason, SettingsUnavailableReason::Replaced { .. }));
        if replaced {
            temps_core::trusted_proxies::set_trusted_proxy_ranges(Default::default());
        }
    }
}

/// See [`ConfigService::withdraw_outbound_exceptions`].
pub(super) fn withdraw_outbound_exceptions_under(_cache: &CacheGuard<'_>) {
    temps_core::tls::set_insecure_tls(false);
    temps_core::url_validation::set_trusted_private_networks(Vec::new());
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_config;
    use super::*;
    use sea_orm::{DatabaseBackend, DbErr, MockDatabase};
    use temps_entities::settings;

    fn row(settings: &AppSettings) -> settings::Model {
        settings::Model {
            id: 1,
            data: settings.to_json(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn domain(preview_domain: &str) -> AppSettings {
        AppSettings {
            preview_domain: preview_domain.to_string(),
            ..AppSettings::default()
        }
    }

    /// One answer of the database per query, in order; every query after them
    /// fails, as during an outage.
    fn service(answers: Vec<Option<AppSettings>>) -> Arc<ConfigService> {
        let mut db = MockDatabase::new(DatabaseBackend::Postgres);
        for answer in answers {
            db = match answer {
                Some(settings) => db.append_query_results(vec![vec![row(&settings)]]),
                None => db.append_query_errors(vec![DbErr::Custom("database is down".into())]),
            };
        }
        Arc::new(ConfigService::new(
            test_config(),
            Arc::new(db.into_connection()),
        ))
    }

    async fn served(service: &Arc<ConfigService>) -> String {
        service
            .settings()
            .await
            .expect("settings are served")
            .preview_domain
            .clone()
    }

    impl ConfigService {
        /// Make the snapshot one that has to be read again.
        pub(in crate::service) fn expire_snapshot(&self) {
            let cached = self.settings_snapshot.load_full().expect("a snapshot");
            self.settings_snapshot.store(Some(Arc::new(CachedSettings {
                settings: Arc::clone(&cached.settings),
                fetched_at: cached.fetched_at,
                unconfirmed: true,
                replaced_at: cached.replaced_at,
            })));
        }
    }

    /// The outbound exceptions and the trusted proxies are process-wide, and any
    /// test that reads settings publishes its own. Whether this process runs
    /// nothing but `test`; if not, runs it in one that does.
    fn has_process_to_itself(test: &str) -> bool {
        if std::env::args().any(|argument| argument == "--exact") {
            return true; // also how nextest runs every test
        }
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "--nocapture"])
            .arg(format!("service::settings_snapshot::tests::{test}"))
            .status()
            .expect("run the test on its own");
        assert!(status.success(), "{test} failed on its own, see above");
        false
    }

    /// Let the reload a request started in the background finish.
    async fn reload_done(service: &ConfigService) {
        drop(service.settings_refresh.lock().await);
    }

    /// Take the place of a reload that the database does not answer.
    async fn hang_a_reload(service: &ConfigService) -> tokio::sync::OwnedMutexGuard<()> {
        let refresh = Arc::clone(&service.settings_refresh).lock_owned().await;
        service.set_reload(SettingsReload::Started(Instant::now()));
        refresh
    }

    // The outage itself: requests keep getting the operator's settings, up to
    // the limit and not past it, and the stored ones once the database is back.
    #[tokio::test(start_paused = true)]
    async fn the_last_known_settings_are_served_through_an_outage_up_to_the_limit() {
        // The first read, three failed ones, then the database is back.
        let svc = service(vec![
            Some(domain("before")),
            None,
            None,
            None,
            Some(domain("after")),
        ]);
        let read_at = Instant::now();
        assert_eq!(served(&svc).await, "before");

        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(served(&svc).await, "before");
        reload_done(&svc).await;
        svc.withdraw_outbound_exceptions().await; // what a lost listener does
        assert_eq!(served(&svc).await, "before");

        tokio::time::advance(UNCONFIRMED_SETTINGS_LIMIT - 2 * UNCONFIRMED_OUTBOUND_LIMIT).await;
        assert_eq!(served(&svc).await, "before");
        reload_done(&svc).await;

        tokio::time::advance(UNCONFIRMED_SETTINGS_LIMIT - read_at.elapsed()).await;
        assert!(
            matches!(
                svc.settings().await,
                Err(ConfigServiceError::SettingsUnavailable {
                    reason: SettingsUnavailableReason::TooOld { age_seconds: 3600 }
                })
            ),
            "settings older than the limit must not be served"
        );
        assert!(svc.last_read_settings().is_none());

        tokio::time::advance(SETTINGS_RELOAD_RETRY).await;
        assert_eq!(served(&svc).await, "after");
    }

    // With nothing it may serve, a request waits for the reload, but never
    // longer than the limit, and its next reads do not wait again.
    #[tokio::test(start_paused = true)]
    async fn a_request_never_waits_longer_than_the_limit() {
        let svc = service(vec![]);
        let _hung = hang_a_reload(&svc).await;

        let asked = Instant::now();
        assert!(matches!(
            svc.settings().await,
            Err(ConfigServiceError::SettingsUnavailable {
                reason: SettingsUnavailableReason::NeverRead
            })
        ));
        assert!(
            asked.elapsed() <= SETTINGS_REQUEST_WAIT + Duration::from_millis(2),
            "waited {:?}",
            asked.elapsed()
        );

        let again = Instant::now();
        assert!(svc.settings().await.is_err());
        assert!(
            again.elapsed() < Duration::from_millis(5),
            "the wait counts from the start of the reload, not from each read"
        );
    }

    // A database that accepts connections and answers nothing: the reload runs
    // apart from the request, which is answered with what is known.
    #[tokio::test]
    async fn a_database_that_does_not_answer_does_not_hold_requests() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut options = sea_orm::ConnectOptions::new(format!(
            "postgresql://user:pass@{}/temps",
            silent.local_addr().expect("address")
        ));
        options.connect_lazy(true);
        let db = sea_orm::Database::connect(options)
            .await
            .expect("lazy connection");
        let svc = Arc::new(ConfigService::new(test_config(), Arc::new(db)));
        {
            let cache = svc.settings_cache.write().await;
            svc.store_settings_snapshot(&cache, Arc::new(domain("known")));
        }
        svc.expire_snapshot();

        let asked = std::time::Instant::now();
        for _ in 0..20 {
            assert_eq!(served(&svc).await, "known");
        }
        assert!(
            asked.elapsed() < Duration::from_secs(5),
            "20 requests took {:?}; only the first may wait, for {SETTINGS_REQUEST_WAIT:?}",
            asked.elapsed()
        );
        assert!(
            svc.settings_refresh.try_lock().is_err(),
            "the reload goes on without the request that started it"
        );
    }

    // A change that was announced is different from a lost connection: the old
    // settings are known to be wrong, and served only while the change is read.
    #[tokio::test(start_paused = true)]
    async fn replaced_settings_are_served_only_until_their_own_limit() {
        let svc = service(vec![
            Some(domain("before")),
            None,
            None,
            Some(domain("after")),
        ]);
        assert_eq!(served(&svc).await, "before");

        svc.invalidate_settings_cache().await;
        assert!(
            svc.last_read_settings().is_none(),
            "a caller that cannot wait must not be told the old settings are current"
        );
        assert_eq!(served(&svc).await, "before");

        // Another announcement does not start the limit again.
        tokio::time::advance(REPLACED_SETTINGS_LIMIT - Duration::from_millis(10)).await;
        {
            let cache = svc.settings_cache.write().await;
            svc.mark_settings_replaced(&cache);
        }
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(matches!(
            svc.settings().await,
            Err(ConfigServiceError::SettingsUnavailable {
                reason: SettingsUnavailableReason::Replaced { seconds_ago: 5 }
            })
        ));

        tokio::time::advance(SETTINGS_RELOAD_RETRY).await;
        assert_eq!(served(&svc).await, "after");
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_change_is_served_at_once() {
        let svc = service(vec![Some(domain("before")), Some(domain("after"))]);
        assert_eq!(served(&svc).await, "before");
        svc.invalidate_settings_cache().await;
        assert_eq!(served(&svc).await, "after");
    }

    // `get_settings` is for callers that act on the answer: it still fails
    // rather than hand out settings known to be outdated.
    #[tokio::test(start_paused = true)]
    async fn get_settings_does_not_return_replaced_settings() {
        let svc = service(vec![Some(domain("before"))]);
        assert_eq!(served(&svc).await, "before");
        svc.invalidate_settings_cache().await;
        assert!(svc.get_settings().await.is_err());
    }

    // After an outage the change nobody announced is read at once, and a read
    // from before the reconnection cannot undo it.
    #[tokio::test(start_paused = true)]
    async fn a_change_missed_by_the_listener_is_read_when_it_reconnects() {
        let svc = service(vec![Some(domain("before")), Some(domain("after"))]);
        assert_eq!(served(&svc).await, "before");
        let started_before = svc.settings_cache.read().await.generation;

        svc.confirm_settings_after_listener_gap().await;
        assert_eq!(served(&svc).await, "after");
        assert!(
            !svc.cache_settings_if_current(started_before, domain("before"))
                .await
        );
        assert_eq!(served(&svc).await, "after");
    }

    // What loosens outbound connections fails closed with the listener; what
    // requests need stays, the proxies visitors come through included.
    #[tokio::test(start_paused = true)]
    async fn a_lost_listener_withdraws_only_the_outbound_exceptions() {
        if !has_process_to_itself("a_lost_listener_withdraws_only_the_outbound_exceptions") {
            return;
        }
        let proxy = std::net::IpAddr::from([10, 20, 0, 1]);
        let trusting = AppSettings {
            insecure_tls: true,
            trusted_private_networks: vec!["192.168.7.0/24".to_string()],
            trusted_proxy_cidrs: vec!["10.20.0.0/16".to_string()],
            ..domain("known")
        };
        let svc = service(vec![Some(trusting.clone()), None, Some(trusting)]);
        assert_eq!(served(&svc).await, "known");
        assert!(temps_core::tls::insecure_tls_enabled());

        svc.withdraw_outbound_exceptions().await;
        assert!(!temps_core::tls::insecure_tls_enabled());
        assert!(temps_core::url_validation::trusted_private_networks().is_empty());
        assert!(temps_core::trusted_proxies::is_trusted_proxy_peer(proxy));
        assert_eq!(served(&svc).await, "known");

        // Connected again, but the row cannot be read yet: the same.
        svc.confirm_settings_after_listener_gap().await;
        assert!(!temps_core::tls::insecure_tls_enabled());
        assert!(temps_core::trusted_proxies::is_trusted_proxy_peer(proxy));
        assert_eq!(served(&svc).await, "known");

        // Read again: what the row says applies again.
        svc.refresh_settings_snapshot().await;
        assert!(temps_core::tls::insecure_tls_enabled());
        assert!(!temps_core::url_validation::trusted_private_networks().is_empty());

        // An announced change that cannot be read withdraws the proxies too,
        // but not while requests are still answered with the previous settings.
        svc.invalidate_settings_cache().await;
        assert!(!temps_core::tls::insecure_tls_enabled());
        tokio::time::advance(REPLACED_SETTINGS_LIMIT - Duration::from_secs(1)).await;
        svc.forget_replaced_proxy_ranges().await;
        assert_eq!(served(&svc).await, "known");
        assert!(temps_core::trusted_proxies::is_trusted_proxy_peer(proxy));

        tokio::time::advance(Duration::from_secs(1)).await;
        svc.forget_replaced_proxy_ranges().await;
        assert!(svc.settings().await.is_err());
        assert!(!temps_core::trusted_proxies::is_trusted_proxy_peer(proxy));
    }

    // A connection that died without an error tells the listener nothing. The
    // exceptions then last for a minute after the last read, not for ever.
    #[tokio::test(start_paused = true)]
    async fn outbound_exceptions_do_not_outlive_an_unreadable_row() {
        if !has_process_to_itself("outbound_exceptions_do_not_outlive_an_unreadable_row") {
            return;
        }
        let trusting = AppSettings {
            insecure_tls: true,
            trusted_private_networks: vec!["192.168.7.0/24".to_string()],
            ..domain("known")
        };
        let svc = service(vec![Some(trusting)]);
        assert_eq!(served(&svc).await, "known");

        tokio::time::advance(UNCONFIRMED_OUTBOUND_LIMIT - Duration::from_secs(1)).await;
        svc.withdraw_unconfirmed_outbound_exceptions().await;
        assert!(temps_core::tls::insecure_tls_enabled());

        tokio::time::advance(Duration::from_secs(1)).await;
        svc.withdraw_unconfirmed_outbound_exceptions().await;
        assert!(!temps_core::tls::insecure_tls_enabled());
        assert!(temps_core::url_validation::trusted_private_networks().is_empty());
        assert_eq!(served(&svc).await, "known", "requests are not affected");
    }

    /// A way to the test database that can be closed, and its URL.
    struct Door {
        url: String,
        open: tokio::sync::watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Door {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Door {
        async fn to(database_url: &str) -> Self {
            let mut url = url::Url::parse(database_url).expect("database URL");
            let upstream = format!(
                "{}:{}",
                url.host_str().expect("database host"),
                url.port().unwrap_or(5432)
            );
            let (open, mut is_open) = tokio::sync::watch::channel(true);
            let door = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            url.set_host(Some("127.0.0.1")).expect("host");
            url.set_port(Some(door.local_addr().expect("address").port()))
                .expect("port");
            let task = tokio::spawn(async move {
                while let Ok((mut client, _)) = door.accept().await {
                    if !*is_open.borrow_and_update() {
                        continue; // accepted and closed, as by a pooler without a backend
                    }
                    let (upstream, mut is_open) = (upstream.clone(), is_open.clone());
                    tokio::spawn(async move {
                        let Ok(mut server) = tokio::net::TcpStream::connect(upstream).await else {
                            return;
                        };
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                            _ = is_open.wait_for(|open| !open) => {}
                        }
                    });
                }
            });
            Self {
                url: url.to_string(),
                open,
                task,
            }
        }
    }

    /// `None`, with a message, when there is no container runtime.
    async fn test_database() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping settings outage test: Docker unavailable: {error}");
                None
            }
            Err(error) => panic!("settings outage test database failed: {error}"),
        }
    }

    /// A settings change by another process, which can reach the database.
    async fn change_elsewhere(elsewhere: &ConfigService, preview_domain: &str) {
        let mut stored = elsewhere.get_settings_uncached().await.expect("read");
        stored.preview_domain = preview_domain.to_string();
        elsewhere.update_settings(stored).await.expect("save");
    }

    /// A service reading through `db`, listening through `listen_url`.
    async fn listening_service(
        db: Arc<sea_orm::DatabaseConnection>,
        listen_url: &str,
    ) -> Arc<ConfigService> {
        let config = super::super::ServerConfig::new(
            "127.0.0.1:3000".to_string(),
            listen_url.to_string(),
            None,
            Some("127.0.0.1:8000".to_string()),
        )
        .expect("server config");
        let svc = Arc::new(ConfigService::new(Arc::new(config), db));
        svc.start_settings_listener();
        assert_eq!(served(&svc).await, "before.example.test");
        tokio::time::sleep(Duration::from_secs(1)).await; // let it subscribe
        svc
    }

    /// How long until the service serves `expected`.
    async fn time_until_served(svc: &Arc<ConfigService>, expected: &str) -> Duration {
        let since = std::time::Instant::now();
        while served(svc).await != expected {
            assert!(
                since.elapsed() < Duration::from_secs(30),
                "{expected} was never served"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        since.elapsed()
    }

    // Only the listener is cut off (a pooler without LISTEN, say): nothing is
    // announced, and every change is still read within the bound.
    #[tokio::test]
    async fn a_change_is_read_in_seconds_when_only_the_listener_is_cut_off() {
        let Some(database) = test_database().await else {
            return;
        };
        let elsewhere = ConfigService::new(test_config(), database.db.clone());
        change_elsewhere(&elsewhere, "before.example.test").await;
        let door = Door::to(&database.database_url).await;
        let svc = listening_service(database.db.clone(), &door.url).await;

        door.open.send(false).expect("cut");
        // At once, and once the listener has failed to reconnect a few times.
        for (wait, domain) in [(0, "first.example.test"), (12, "second.example.test")] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            change_elsewhere(&elsewhere, domain).await;
            let took = time_until_served(&svc, domain).await;
            assert!(
                took <= 2 * SETTINGS_CACHE_TTL,
                "{domain} was read only after {took:?}"
            );
        }
    }

    // This process alone is cut off from the database while the settings
    // change elsewhere: requests are answered with what is known, and with the
    // change soon after the database can be reached.
    #[tokio::test]
    async fn requests_outlive_a_database_outage_and_then_see_what_changed() {
        let Some(database) = test_database().await else {
            return;
        };
        let elsewhere = ConfigService::new(test_config(), database.db.clone());
        change_elsewhere(&elsewhere, "before.example.test").await;
        let door = Door::to(&database.database_url).await;
        let mut options = sea_orm::ConnectOptions::new(door.url.clone());
        options.acquire_timeout(Duration::from_secs(5));
        let db = sea_orm::Database::connect(options).await.expect("connect");
        let svc = listening_service(Arc::new(db), &door.url).await;

        door.open.send(false).expect("cut");
        change_elsewhere(&elsewhere, "after.example.test").await;

        // Past the 5s back-off and the failed reconnection that used to take
        // the settings away.
        let cut = std::time::Instant::now();
        let mut slowest = Duration::ZERO;
        while cut.elapsed() < Duration::from_secs(9) {
            let asked = std::time::Instant::now();
            assert_eq!(
                served(&svc).await,
                "before.example.test",
                "{:?} into the outage",
                cut.elapsed()
            );
            slowest = slowest.max(asked.elapsed());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            slowest < Duration::from_secs(3),
            "one read took {slowest:?}"
        );

        door.open.send(true).expect("restore");
        let took = time_until_served(&svc, "after.example.test").await;
        assert!(took <= 2 * SETTINGS_CACHE_TTL, "read only after {took:?}");
    }
}
