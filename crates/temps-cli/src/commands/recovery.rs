// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Ways back in for an operator with access to the host, when second-person
//! approvals are on and no second person is left (ADR-136).
//!
//! `temps approvals disable` turns approvals off; `temps restore-admin`
//! brings an administrator back. Neither asks anybody: whoever can run them
//! already holds the database credentials. Both write an audit event, so an
//! administrator sees afterwards that it happened.

use std::sync::Arc;

use chrono::Utc;
use clap::{Args, Subcommand};
use colored::Colorize;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use serde::Serialize;
use temps_core::{AuditLogger, AuditOperation};
use temps_entities::types::RoleType;
use temps_entities::{roles, user_roles, users};
use tracing::{error, info};

pub(crate) const HOST_USER_AGENT: &str = "temps-cli (host)";

#[derive(Args)]
pub struct DatabaseArgs {
    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    /// When unset, the installed `temps serve` service's URL is used.
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    pub database_url: Option<String>,
}

#[derive(Args)]
pub struct ApprovalsCommand {
    #[command(subcommand)]
    pub command: ApprovalsSubcommand,
}

#[derive(Subcommand)]
pub enum ApprovalsSubcommand {
    /// Turn second-person approvals off without an approval, when no second
    /// administrator is left who could give one
    Disable(DatabaseArgs),
}

#[derive(Args)]
pub struct RestoreAdminCommand {
    /// Email of the account to bring back, as it was before it was deleted
    #[arg(long, required_unless_present = "user_id")]
    pub email: Option<String>,

    /// ID of the account, when several deleted accounts had the same email
    #[arg(long, conflicts_with = "email")]
    pub user_id: Option<i32>,

    #[command(flatten)]
    pub database: DatabaseArgs,
}

/// What a host command changed. It has no actor: nobody was signed in.
#[derive(Serialize)]
struct HostRecoveryAudit {
    #[serde(skip)]
    operation: &'static str,
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_user_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    undeleted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    admin_role_granted: Option<bool>,
}

impl AuditOperation for HostRecoveryAudit {
    fn operation_type(&self) -> String {
        self.operation.to_string()
    }
    fn user_id(&self) -> Option<i32> {
        None
    }
    fn ip_address(&self) -> Option<String> {
        None
    }
    fn user_agent(&self) -> &str {
        HOST_USER_AGENT
    }
    fn serialize(&self) -> temps_core::AuditResult<String> {
        serde_json::to_string(self).map_err(|source| temps_core::AuditError::Serialize {
            operation: self.operation.to_string(),
            source,
        })
    }
}

/// Write the event. The change itself stands if that fails: this is how an
/// operator gets back in.
async fn record(audit: &dyn AuditLogger, event: HostRecoveryAudit) {
    if let Err(error) = audit.create_audit_log(&event).await {
        error!(operation = event.operation, %error, "Failed to write the audit event");
    }
}

/// The audit sink of a one-shot command. No event here has a client address,
/// so the geolocation service is never consulted.
pub(crate) fn audit_logger(db: Arc<DatabaseConnection>) -> temps_audit::AuditService {
    let geoip = Arc::new(temps_geo::GeoIpService::Mock(
        temps_geo::MockGeoIpService::new(),
    ));
    let addresses = Arc::new(temps_geo::IpAddressService::new(db.clone(), geoip));
    temps_audit::AuditService::new(db, addresses)
}

/// Turn approvals off; `false` when they were off already.
async fn disable_approvals(
    db: &DatabaseConnection,
    audit: &dyn AuditLogger,
) -> anyhow::Result<bool> {
    let were_on = temps_auth::approvals::disable_approvals_from_host(db)
        .await
        .map_err(|error| anyhow::anyhow!("Approvals could not be turned off: {error}"))?;
    if were_on {
        record(
            audit,
            HostRecoveryAudit {
                operation: "APPROVALS_DISABLED_FROM_HOST",
                source: "temps approvals disable",
                target_user_id: None,
                undeleted: None,
                admin_role_granted: None,
            },
        )
        .await;
    }
    Ok(were_on)
}

/// Give `user_id` the admin role unless they have it; whether it was given.
pub(crate) async fn grant_admin(db: &DatabaseConnection, user_id: i32) -> anyhow::Result<bool> {
    let role = roles::Entity::find()
        .filter(roles::Column::Name.eq(RoleType::Admin.as_str()))
        .one(db)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("This installation has no admin role yet; run `temps setup` first")
        })?;
    let held = user_roles::Entity::find()
        .filter(user_roles::Column::UserId.eq(user_id))
        .filter(user_roles::Column::RoleId.eq(role.id))
        .one(db)
        .await?;
    if held.is_some() {
        return Ok(false);
    }
    let now = Utc::now();
    user_roles::ActiveModel {
        user_id: Set(user_id),
        role_id: Set(role.id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(true)
}

/// What bringing an administrator back changed.
#[derive(Debug, PartialEq, Eq)]
struct RestoredAdministrator {
    user_id: i32,
    email: String,
    undeleted: bool,
    admin_role_granted: bool,
    /// A second factor is required before sensitive actions from now on.
    second_factor_rule_started: bool,
}

impl RestoredAdministrator {
    /// What the operator is told.
    fn summary(&self) -> String {
        let account = if self.undeleted || self.admin_role_granted {
            format!(
                "{} (ID {}) is an administrator again.",
                self.email, self.user_id
            )
        } else {
            format!("{} is already an administrator.", self.email)
        };
        if self.second_factor_rule_started {
            format!(
                "{account} They have a second factor, so it is now required before sensitive \
                 actions, as set up for this installation: an API key can no longer create keys, \
                 users or nodes. Change it under Settings > Security."
            )
        } else if self.undeleted || self.admin_role_granted {
            account
        } else {
            format!("{account} Nothing changed.")
        }
    }
}

/// Which account the operator means.
enum Account<'a> {
    Email(&'a str),
    Id(i32),
}

/// The account, live or deleted. A live one with the email wins: it is who
/// signs in with that address now.
async fn find_account(
    db: &DatabaseConnection,
    account: Account<'_>,
) -> anyhow::Result<users::Model> {
    let email = match account {
        Account::Id(user_id) => {
            return users::Entity::find_by_id(user_id)
                .one(db)
                .await?
                .ok_or_else(|| anyhow::anyhow!("There is no account with ID {user_id}"));
        }
        Account::Email(email) => email.trim().to_lowercase(),
    };
    if let Some(user) = users::Entity::find()
        .filter(users::Column::Email.eq(email.as_str()))
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
    {
        return Ok(user);
    }
    let mut deleted = temps_auth::UserService::deleted_users_with_email(db, &email)
        .await
        .map_err(|error| anyhow::anyhow!("Deleted accounts could not be read: {error}"))?;
    match (deleted.pop(), deleted.is_empty()) {
        (None, _) => Err(anyhow::anyhow!(
            "There is no account, live or deleted, with the email {email}"
        )),
        (Some(user), true) => Ok(user),
        // An address is not proof of whose account it was.
        (Some(last), false) => {
            let ids: Vec<String> = deleted
                .iter()
                .chain(std::iter::once(&last))
                .map(|user| user.id.to_string())
                .collect();
            Err(anyhow::anyhow!(
                "Several deleted accounts had the email {email} (IDs {}). Name one with --user-id",
                ids.join(", ")
            ))
        }
    }
}

async fn restore_administrator(
    db: &DatabaseConnection,
    audit: &dyn AuditLogger,
    account: Account<'_>,
) -> anyhow::Result<RestoredAdministrator> {
    let user = find_account(db, account).await?;
    let undeleted = user.deleted_at.is_some();
    let email = if undeleted {
        temps_auth::UserService::restore_deleted_user(db, user.id)
            .await
            .map_err(|error| {
                anyhow::anyhow!("Account {} could not be brought back: {error}", user.id)
            })?
            .user
            .email
    } else {
        user.email
    };
    let admin_role_granted = grant_admin(db, user.id).await?;
    if undeleted || admin_role_granted {
        record(
            audit,
            HostRecoveryAudit {
                operation: "ADMIN_RESTORED_FROM_HOST",
                source: "temps restore-admin",
                target_user_id: Some(user.id),
                undeleted: Some(undeleted),
                admin_role_granted: Some(admin_role_granted),
            },
        )
        .await;
    }
    let second_factor_rule_started = start_second_factor_rule(db, audit, user.id).await;
    Ok(RestoredAdministrator {
        user_id: user.id,
        email,
        undeleted,
        admin_role_granted,
        second_factor_rule_started,
    })
}

/// The second factor rule of a new installation waits for an administrator who
/// has one, which may be who just came back. They are back either way, and the
/// next sign-in with a second factor tries again. Returns whether it started.
async fn start_second_factor_rule(
    db: &DatabaseConnection,
    audit: &dyn AuditLogger,
    user_id: i32,
) -> bool {
    match temps_config::turn_on_awaited_second_factor_rule(db).await {
        Ok(false) => false,
        Ok(true) => {
            info!(
                user_id,
                "An administrator has a second factor: it is now required before sensitive actions"
            );
            record(
                audit,
                HostRecoveryAudit {
                    operation: "SECOND_FACTOR_RULE_TURNED_ON",
                    source: "temps restore-admin",
                    target_user_id: Some(user_id),
                    undeleted: None,
                    admin_role_granted: None,
                },
            )
            .await;
            true
        }
        Err(error) => {
            error!(
                user_id,
                %error,
                "Failed to turn on the second factor rule that waits for an administrator"
            );
            false
        }
    }
}

fn connect(
    database: &DatabaseArgs,
) -> anyhow::Result<(tokio::runtime::Runtime, Arc<DatabaseConnection>)> {
    let url = crate::database_url_source::resolve_database_url(
        database.database_url.as_deref(),
        crate::database_url_source::UrlDiscovery::InstalledService,
    )?;
    url.announce_discovery();
    let runtime = tokio::runtime::Runtime::new()?;
    let db = runtime.block_on(temps_schema::establish_connection(url.url()))?;
    Ok((runtime, db))
}

impl ApprovalsCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        match self.command {
            ApprovalsSubcommand::Disable(database) => {
                let (runtime, db) = connect(&database)?;
                let audit = audit_logger(db.clone());
                if runtime.block_on(disable_approvals(db.as_ref(), &audit))? {
                    info!("Second-person approvals turned off from the host");
                    println!(
                        "{}",
                        "✅ Second-person approvals are off. Requests that were waiting still \
                         need an approval; send the change again instead."
                            .bright_green()
                    );
                    println!("Turn them on again in the console, under Settings > Approvals.");
                } else {
                    println!("Second-person approvals were already off; nothing changed.");
                }
                Ok(())
            }
        }
    }
}

impl RestoreAdminCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        let account = match (&self.email, self.user_id) {
            (_, Some(user_id)) => Account::Id(user_id),
            (Some(email), None) => Account::Email(email),
            (None, None) => anyhow::bail!("Name the account with --email or --user-id"),
        };
        let (runtime, db) = connect(&self.database)?;
        let audit = audit_logger(db.clone());
        let restored = runtime.block_on(restore_administrator(db.as_ref(), &audit, account))?;
        info!(
            user_id = restored.user_id,
            undeleted = restored.undeleted,
            admin_role_granted = restored.admin_role_granted,
            "Administrator restored from the host"
        );
        println!("{}", format!("✅ {}", restored.summary()).bright_green());
        println!(
            "To set a new password: temps reset-admin-password --email {}",
            restored.email
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(String, String)>>);

    #[async_trait::async_trait]
    impl AuditLogger for Recorded {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            assert_eq!(operation.user_id(), None, "nobody was signed in");
            self.0
                .lock()
                .unwrap()
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    impl Recorded {
        fn operations(&self) -> Vec<String> {
            let recorded = self.0.lock().unwrap();
            recorded.iter().map(|(name, _)| name.clone()).collect()
        }
    }

    async fn test_db() -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                None
            }
            Err(error) => panic!("test database setup failed: {error}"),
        }
    }

    async fn admin_role(db: &DatabaseConnection) {
        let now = Utc::now();
        roles::ActiveModel {
            name: Set(RoleType::Admin.as_str().to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    async fn account(
        db: &DatabaseConnection,
        email: String,
        deleted_at: Option<chrono::DateTime<Utc>>,
    ) -> i32 {
        let now = Utc::now();
        users::ActiveModel {
            email: Set(email),
            name: Set("Someone".to_string()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            deleted_at: Set(deleted_at),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
        .id
    }

    #[tokio::test]
    async fn approvals_are_turned_off_and_the_rest_of_the_settings_kept() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        let audit = Recorded::default();
        assert!(!disable_approvals(db, &audit).await.unwrap());
        assert!(audit.operations().is_empty(), "nothing changed");

        // The row exists since the migration.
        temps_entities::approval_settings::ActiveModel {
            id: Set(temps_entities::approval_settings::SETTINGS_ROW_ID),
            enabled: Set(true),
            approver_mfa_min_age_hours: Set(48),
            request_ttl_hours: Set(6),
            ..Default::default()
        }
        .update(db)
        .await
        .unwrap();
        assert!(disable_approvals(db, &audit).await.unwrap());
        let settings = temps_auth::approvals::load_approval_settings(db)
            .await
            .unwrap();
        assert!(!settings.enabled);
        assert_eq!(settings.approver_mfa_min_age_hours, 48);
        assert_eq!(settings.request_ttl_hours, 6);
        assert_eq!(audit.operations(), ["APPROVALS_DISABLED_FROM_HOST"]);
    }

    #[tokio::test]
    async fn a_deleted_administrator_comes_back_by_the_email_they_had() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        admin_role(db).await;
        let audit = Recorded::default();
        let gone = Utc::now();
        let stored = format!("deleted_{}_ops@example.com", gone.timestamp());
        let id = account(db, stored, Some(gone)).await;
        // Another deleted account whose address only ends the same.
        let other = format!("deleted_{}_devops@example.com", gone.timestamp());
        let neighbour = account(db, other, Some(gone)).await;

        let restored = restore_administrator(db, &audit, Account::Email("Ops@example.com"))
            .await
            .unwrap();
        assert_eq!(
            restored,
            RestoredAdministrator {
                user_id: id,
                email: "ops@example.com".to_string(),
                undeleted: true,
                admin_role_granted: true,
                second_factor_rule_started: false,
            }
        );
        let untouched = users::Entity::find_by_id(neighbour)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(untouched.deleted_at.is_some());

        // Run again, it changes nothing and says so.
        let again = restore_administrator(db, &audit, Account::Id(id))
            .await
            .unwrap();
        assert!(!again.undeleted && !again.admin_role_granted);
        assert!(again.summary().ends_with("Nothing changed."));
        assert_eq!(audit.operations(), ["ADMIN_RESTORED_FROM_HOST"]);
    }

    /// The rule of a new installation starts with the first administrator who
    /// has a second factor, also when they are brought back on the host.
    #[tokio::test]
    async fn an_administrator_with_a_second_factor_starts_the_rule_that_waits() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        admin_role(db).await;
        let now = Utc::now();
        temps_entities::settings::ActiveModel {
            id: Set(1),
            data: Set(serde_json::json!({ "second_factor_awaits_administrator": true })),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap();
        let rule = || async {
            let row = temps_entities::settings::Entity::find_by_id(1)
                .one(db)
                .await
                .unwrap()
                .unwrap();
            row.data["require_mfa_for_sensitive_actions"] == true
        };
        let audit = Recorded::default();
        let without = account(db, "without@example.com".to_string(), None).await;
        restore_administrator(db, &audit, Account::Id(without))
            .await
            .unwrap();
        assert!(!rule().await);

        let with = account(db, "with@example.com".to_string(), None).await;
        users::ActiveModel {
            id: Set(with),
            mfa_enabled: Set(true),
            ..Default::default()
        }
        .update(db)
        .await
        .unwrap();
        // The account itself needs no change, and the operator still learns
        // what did.
        grant_admin(db, with).await.unwrap();
        let restored = restore_administrator(db, &audit, Account::Id(with))
            .await
            .unwrap();
        assert!(rule().await);
        assert!(!restored.undeleted && !restored.admin_role_granted);
        let summary = restored.summary();
        assert!(summary.contains("required before sensitive"), "{summary}");
        assert!(!summary.contains("Nothing changed"), "{summary}");
        assert_eq!(
            audit.operations(),
            ["ADMIN_RESTORED_FROM_HOST", "SECOND_FACTOR_RULE_TURNED_ON"]
        );
    }

    #[tokio::test]
    async fn an_email_two_deleted_accounts_had_restores_neither() {
        let Some(test_db) = test_db().await else {
            return;
        };
        let db = test_db.db.as_ref();
        admin_role(db).await;
        for seconds in [10, 20] {
            let gone = Utc::now() - chrono::Duration::seconds(seconds);
            let stored = format!("deleted_{}_ops@example.com", gone.timestamp());
            account(db, stored, Some(gone)).await;
        }
        let audit = Recorded::default();
        let error = restore_administrator(db, &audit, Account::Email("ops@example.com"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--user-id"), "{error}");
        assert!(audit.operations().is_empty());
        let missing = restore_administrator(db, &audit, Account::Email("nobody@example.com"))
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("no account"), "{missing}");
    }
}
