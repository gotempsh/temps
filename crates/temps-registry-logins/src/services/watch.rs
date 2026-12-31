// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Trying the stored logins once in a while, and telling someone before one
//! expires and when a registry stops accepting it.
//!
//! One pass costs one or two requests per login, one after the other. A
//! notification is an episode: sent once, and again only after the login
//! worked in between or got another expiry date.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationService, NotificationType,
};
use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

use super::login_service::{RegistryLogin, RegistryLoginService};
use crate::check::{CheckResult, CheckStatus, LoginChecker, LoginToCheck};
use crate::error::RegistryLoginError;

const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// Leaves startup alone.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(2 * 60);
const PAGE: u64 = 50;
/// How long before its expiry a login is announced.
pub const EXPIRY_NOTICE_DAYS: i64 = 7;

/// How many logins can record and announce an answer at once, at most.
const ANNOUNCERS: usize = 16;

pub struct RegistryLoginWatch {
    logins: Arc<RegistryLoginService>,
    checker: Arc<dyn LoginChecker>,
    notifications: Option<Arc<dyn NotificationService>>,
    /// Held from storing an answer until it is announced, by login ID modulo
    /// the length: without it a check on request and the hourly one could
    /// store "working" last and leave the "rejected" of the other announced.
    announcing: [tokio::sync::Mutex<()>; ANNOUNCERS],
}

impl RegistryLoginWatch {
    pub fn new(
        logins: Arc<RegistryLoginService>,
        checker: Arc<dyn LoginChecker>,
        notifications: Option<Arc<dyn NotificationService>>,
    ) -> Self {
        Self {
            logins,
            checker,
            notifications,
            announcing: Default::default(),
        }
    }

    /// Check every login on an interval, for as long as the process runs.
    pub async fn run(self: Arc<Self>) {
        self.logins.follow_settings().await;
        tokio::time::sleep(FIRST_CHECK_AFTER).await;
        let mut ticker = tokio::time::interval(CHECK_EVERY);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(error) = self.check_all(Utc::now()).await {
                warn!("The registry logins were not all checked; trying again later: {error}");
            }
        }
    }

    pub(crate) async fn check_all(&self, now: DateTime<Utc>) -> Result<(), RegistryLoginError> {
        self.logins.follow_settings().await;
        let mut after = 0;
        loop {
            let page = self.logins.enabled_after(after, PAGE).await?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = last.id();
            for listed in &page {
                // One login that cannot be read does not hide the others.
                if let Err(error) = self.watch(listed.id(), now).await {
                    warn!(
                        login_id = listed.id(),
                        "Registry login not checked: {error}"
                    );
                }
            }
        }
    }

    /// Read again, since the checks before it on the page took their time: a
    /// login changed, turned off or deleted meanwhile is not announced as it
    /// was.
    async fn watch(&self, login_id: i32, now: DateTime<Utc>) -> Result<(), RegistryLoginError> {
        let login = match self.logins.get(login_id).await {
            Ok(login) => login,
            Err(RegistryLoginError::NotFound { .. }) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !login.row().enabled {
            return Ok(());
        }
        self.announce_expiry(&login, now).await;
        self.check(&login).await
    }

    /// Try one login now, store the answer and return the login with it.
    pub async fn check_now(&self, login_id: i32) -> Result<RegistryLogin, RegistryLoginError> {
        let login = self.logins.get(login_id).await?;
        self.check(&login).await?;
        self.logins.get(login_id).await
    }

    async fn check(&self, login: &RegistryLogin) -> Result<(), RegistryLoginError> {
        let row = login.row();
        let password = self.logins.password_of(row)?;
        let result = self
            .checker
            .check(LoginToCheck {
                registry: &row.registry,
                plain_http: row.plain_http,
                username: &row.username,
                password: &password,
            })
            .await;
        debug!(
            login_id = row.id,
            status = result.status.as_str(),
            "Checked a registry login"
        );
        let _announcing = self.announcing[row.id.unsigned_abs() as usize % ANNOUNCERS]
            .lock()
            .await;
        if self.logins.record_check(login, &result).await? {
            self.announce_check(login, &result).await;
        }
        Ok(())
    }

    async fn announce_check(&self, login: &RegistryLogin, result: &CheckResult) {
        let row = login.row();
        let key = format!("registry-login-rejected:{}", row.id);
        match result.status {
            CheckStatus::Rejected => {
                self.open(
                    login,
                    &key,
                    format!("The login for {} stopped working", row.registry),
                    format!(
                        "{} no longer accepts the login \"{}\". Deployments that pull private \
                         images from it fail until its password is replaced under Settings, \
                         Docker registry.",
                        row.registry, row.name
                    ),
                    NotificationType::Error,
                )
                .await;
            }
            CheckStatus::Working => {
                if let Some(notifications) = &self.notifications {
                    if let Err(error) = notifications.close_episode(&key).await {
                        warn!(
                            login_id = row.id,
                            "Could not close a registry login warning: {error}"
                        );
                    }
                }
            }
            // An outage says nothing about the account.
            CheckStatus::Unchecked | CheckStatus::Unreachable | CheckStatus::Blocked => {}
        }
    }

    async fn announce_expiry(&self, login: &RegistryLogin, now: DateTime<Utc>) {
        let row = login.row();
        let Some(expires_at) = row.expires_at else {
            return;
        };
        let day = expires_at.format("%Y-%m-%d");
        // The date is part of the key: a new one is announced again.
        let key = format!(
            "registry-login-expiry:{}:{}",
            row.id,
            expires_at.timestamp()
        );
        if expires_at <= now {
            self.open(
                login,
                &format!("{key}:passed"),
                format!("The login for {} expired", row.registry),
                format!(
                    "The login \"{}\" for {} expired on {day}. Replace its password under \
                     Settings, Docker registry.",
                    row.name, row.registry
                ),
                NotificationType::Error,
            )
            .await;
        } else if expires_at <= now + chrono::Duration::days(EXPIRY_NOTICE_DAYS) {
            self.open(
                login,
                &format!("{key}:soon"),
                format!("The login for {} expires on {day}", row.registry),
                format!(
                    "The login \"{}\" for {} expires on {day}. Replace its password under \
                     Settings, Docker registry, before deployments stop pulling private images.",
                    row.name, row.registry
                ),
                NotificationType::Warning,
            )
            .await;
        }
    }

    async fn open(
        &self,
        login: &RegistryLogin,
        key: &str,
        title: String,
        message: String,
        notification_type: NotificationType,
    ) {
        let Some(notifications) = &self.notifications else {
            return;
        };
        let (priority, severity) = match notification_type {
            NotificationType::Error => (NotificationPriority::High, "error"),
            _ => (NotificationPriority::Normal, "warning"),
        };
        let notification = NotificationData {
            title,
            message,
            notification_type,
            priority,
            severity: Some(severity.to_string()),
            metadata: [
                ("kind".to_string(), "registry_login".to_string()),
                ("registry_login_id".to_string(), login.id().to_string()),
            ]
            .into(),
            ..Default::default()
        };
        if let Err(error) = notifications.open_episode(key, notification).await {
            warn!(
                login_id = login.id(),
                "Could not send a registry login warning: {error}"
            );
        }
    }
}
