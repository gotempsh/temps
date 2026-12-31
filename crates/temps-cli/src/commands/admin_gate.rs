// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps admin-gate clear`: empty the console access allowlist from the host.
//!
//! The console refuses to save an allowlist that would exclude the address
//! saving it, but an allowlist that was right when it was saved can stop
//! being right: the operator's address changes, a VPN is retired. With no
//! session left that the allowlist still admits, nothing in the console can
//! fix it. This command is the way back in for whoever controls the host:
//! it needs the database, like `temps reset-admin-password`, and nothing the
//! allowlist guards.
//!
//! The running `temps serve` and `temps proxy` apply the change on their own;
//! nothing is restarted. Sign-in is still required afterwards.

use std::sync::Arc;

use clap::{Args, Subcommand};
use colored::Colorize;
use serde::Serialize;
use temps_audit::AuditService;
use temps_core::{AuditLogger, AuditOperation};
use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};
use tracing::{debug, error, info};

use crate::commands::serve::admin_gate_service::{
    clear_stored_lists, AdminGateSettings, ClearOutcome, PreviousAdminGate,
};

/// Recorded as the user agent of the audit entry: the change did not come
/// through the API, so there is no client to name.
const HOST_COMMAND_USER_AGENT: &str = "temps admin-gate clear (host command)";

#[derive(Args)]
pub struct AdminGateCommand {
    #[command(subcommand)]
    command: AdminGateSubcommand,
}

#[derive(Subcommand)]
enum AdminGateSubcommand {
    /// Empty the stored console access allowlist, so the console is reachable from any address again (sign-in is still required)
    Clear(ClearArgs),
}

#[derive(Args)]
struct ClearArgs {
    /// Database connection URL. Prefer TEMPS_DATABASE_URL (or TEMPS_DATABASE_URL_FILE / the systemd credential temps_database_url): the flag form puts the password in the process command line
    /// When unset, the installed `temps serve` service's URL is used.
    #[arg(long, env = "TEMPS_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,
}

/// The audit record of a clear: what was stored, by whom it cannot say.
#[derive(Debug, Clone, Serialize)]
struct AdminGateClearedAudit {
    /// Always `host_command`: the change was made with database access on
    /// the host, not by a signed-in user.
    source: &'static str,
    old_allowed_ips: Vec<String>,
    old_allowed_hosts: Vec<String>,
    /// Kept as it was.
    trust_forwarded_for: bool,
    /// The stored document, as JSON text, when it could not be parsed (the
    /// `old_*` fields are then empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    old_unreadable_document: Option<String>,
    /// Set when no allowlist document was stored and explicit empty rules
    /// were written, so running processes stop enforcing the one they last
    /// loaded.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    old_document_missing: bool,
}

impl AuditOperation for AdminGateClearedAudit {
    fn operation_type(&self) -> String {
        "ADMIN_GATE_CLEARED".to_string()
    }

    fn user_id(&self) -> Option<i32> {
        None
    }

    fn ip_address(&self) -> Option<String> {
        None
    }

    fn user_agent(&self) -> &str {
        HOST_COMMAND_USER_AGENT
    }

    fn serialize(&self) -> temps_core::AuditResult<String> {
        temps_core::serialize_audit_operation(self)
    }
}

/// What a clear removed, for the summary printed to the operator.
#[derive(Debug, PartialEq, Eq)]
enum Cleared {
    /// There is no settings row, and none is created. A running server can
    /// only still hold an allowlist it loaded before the row went away; it
    /// drops it when restarted.
    NoSettingsRow,
    /// The stored lists were already empty.
    AlreadyEmpty,
    /// No allowlist document was stored; explicit empty rules were written,
    /// which a running server converges on (it keeps its last allowlist
    /// while the document is missing).
    MissingDocument,
    Rules {
        allowed_ips: Vec<String>,
        allowed_hosts: Vec<String>,
    },
    /// The stored document could not be read and was replaced.
    Unreadable,
}

/// Clear the stored allowlist and record it. A failed audit write is logged
/// and does not undo the clear: the operator is locked out until it lands.
async fn clear(
    db: &sea_orm::DatabaseConnection,
    audit: &dyn AuditLogger,
) -> anyhow::Result<Cleared> {
    let (rules, old_unreadable_document, cleared) = match clear_stored_lists(db).await? {
        ClearOutcome::NoSettingsRow => return Ok(Cleared::NoSettingsRow),
        ClearOutcome::AlreadyEmpty => return Ok(Cleared::AlreadyEmpty),
        ClearOutcome::WroteMissingDocument => {
            (AdminGateSettings::default(), None, Cleared::MissingDocument)
        }
        ClearOutcome::Cleared(PreviousAdminGate::Rules(rules)) => {
            let cleared = Cleared::Rules {
                allowed_ips: rules.allowed_ips.clone(),
                allowed_hosts: rules.allowed_hosts.clone(),
            };
            (rules, None, cleared)
        }
        ClearOutcome::Cleared(PreviousAdminGate::Unreadable(raw)) => {
            (AdminGateSettings::default(), Some(raw), Cleared::Unreadable)
        }
    };
    info!(
        allowed_ips = rules.allowed_ips.len(),
        allowed_hosts = rules.allowed_hosts.len(),
        unreadable = old_unreadable_document.is_some(),
        document_missing = cleared == Cleared::MissingDocument,
        "Cleared the stored console access allowlist from the host"
    );
    let record = AdminGateClearedAudit {
        source: "host_command",
        old_allowed_ips: rules.allowed_ips,
        old_allowed_hosts: rules.allowed_hosts,
        trust_forwarded_for: rules.trust_forwarded_for,
        old_unreadable_document,
        old_document_missing: cleared == Cleared::MissingDocument,
    };
    if let Err(e) = audit.create_audit_log(&record).await {
        error!("Failed to write ADMIN_GATE_CLEARED audit log: {}", e);
    }
    Ok(cleared)
}

fn print_outcome(cleared: &Cleared) {
    println!();
    match cleared {
        Cleared::NoSettingsRow => {
            println!(
                "{}",
                "No settings are stored, so there is no console access allowlist to clear and nothing was written."
                    .bright_white()
            );
            println!(
                "{}",
                "If the running server still refuses your address, it is enforcing an allowlist it loaded before its settings went away: restart it and it comes up without one."
                    .bright_white()
            );
        }
        Cleared::AlreadyEmpty => {
            println!(
                "{}",
                "The stored console access allowlist is already empty: nothing in the database restricts who reaches the console."
                    .bright_white()
            );
        }
        Cleared::MissingDocument => {
            println!(
                "{}",
                "✅ No console access allowlist was stored; an explicit empty one was written."
                    .bright_green()
            );
            println!(
                "{}",
                "A running server keeps the allowlist it last loaded while none is stored; it applies the empty one within a minute, without a restart."
                    .bright_white()
            );
        }
        Cleared::Rules {
            allowed_ips,
            allowed_hosts,
        } => {
            println!("{}", "✅ Console access allowlist cleared.".bright_green());
            if !allowed_ips.is_empty() {
                println!(
                    "{} {}",
                    "Removed addresses:".bright_white().bold(),
                    allowed_ips.join(", ")
                );
            }
            if !allowed_hosts.is_empty() {
                println!(
                    "{} {}",
                    "Removed hosts:".bright_white().bold(),
                    allowed_hosts.join(", ")
                );
            }
            println!(
                "{}",
                "The running server applies this within a minute, without a restart. The console is reachable from any address again; sign-in is still required."
                    .bright_white()
            );
        }
        Cleared::Unreadable => {
            println!(
                "{}",
                "✅ The stored console access allowlist could not be read and was replaced by an empty one."
                    .bright_green()
            );
            println!(
                "{}",
                "The running server applies this within a minute, without a restart."
                    .bright_white()
            );
        }
    }
    println!(
        "{}",
        "An allowlist given to the server through TEMPS_ADMIN_ALLOWED_IPS / TEMPS_ADMIN_ALLOWED_HOSTS is not stored and is still in force: remove it from the service's environment and restart to lift it."
            .bright_white()
    );
    println!();
}

/// The audit sink of a one-shot command: no request, so no client address is
/// ever resolved and the geolocation reader is never consulted.
fn audit_logger(db: Arc<sea_orm::DatabaseConnection>) -> Arc<dyn AuditLogger> {
    let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
    let ip_service = Arc::new(IpAddressService::new(db.clone(), geoip));
    Arc::new(AuditService::new(db, ip_service))
}

impl AdminGateCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        let AdminGateSubcommand::Clear(args) = self.command;
        let database = crate::database_url_source::resolve_database_url(
            args.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::InstalledService,
        )?;
        database.announce_discovery();

        debug!("Initializing database connection...");
        let rt = tokio::runtime::Runtime::new()?;
        let db = rt.block_on(temps_schema::establish_connection(database.url()))?;
        let audit = audit_logger(db.clone());
        let cleared = rt.block_on(clear(db.as_ref(), audit.as_ref()))?;
        print_outcome(&cleared);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use clap::Parser;
    use sea_orm::{DatabaseBackend, MockDatabase};

    use super::*;

    /// One recorded entry: operation, user, user agent, serialized body.
    type AuditEntry = (String, Option<i32>, String, String);

    #[derive(Default)]
    struct RecordingAudit {
        entries: Mutex<Vec<AuditEntry>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl AuditLogger for RecordingAudit {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            if self.fail {
                return Err(temps_core::AuditError::write(
                    operation.operation_type(),
                    "audit store unavailable",
                ));
            }
            self.entries.lock().expect("entries").push((
                operation.operation_type(),
                operation.user_id(),
                operation.user_agent().to_string(),
                operation.serialize()?,
            ));
            Ok(())
        }
    }

    fn settings_row(data: serde_json::Value) -> temps_entities::settings::Model {
        temps_entities::settings::Model {
            id: 1,
            data,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn restricted() -> serde_json::Value {
        serde_json::json!({
            "admin_gate": {
                "allowed_ips": ["192.0.2.10"],
                "allowed_hosts": ["console.example.test"],
                "trust_forwarded_for": true
            }
        })
    }

    /// A database holding `stored`, answering the locked read and the update.
    fn db_with(stored: serde_json::Value) -> sea_orm::DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row(stored.clone())]])
            .append_query_results(vec![vec![settings_row(stored)]])
            .into_connection()
    }

    #[tokio::test]
    async fn a_clear_reports_and_audits_what_it_removed() {
        let audit = RecordingAudit::default();
        let cleared = clear(&db_with(restricted()), &audit).await.expect("clear");
        assert_eq!(
            cleared,
            Cleared::Rules {
                allowed_ips: vec!["192.0.2.10".to_string()],
                allowed_hosts: vec!["console.example.test".to_string()],
            }
        );

        let entries = audit.entries.lock().expect("entries");
        assert_eq!(entries.len(), 1);
        let (operation, user_id, user_agent, body) = &entries[0];
        assert_eq!(operation, "ADMIN_GATE_CLEARED");
        assert_eq!(*user_id, None, "no signed-in user made this change");
        assert_eq!(user_agent, HOST_COMMAND_USER_AGENT);
        let body: serde_json::Value = serde_json::from_str(body).expect("audit json");
        assert_eq!(body["source"], "host_command");
        assert_eq!(body["old_allowed_ips"], serde_json::json!(["192.0.2.10"]));
        assert_eq!(
            body["old_allowed_hosts"],
            serde_json::json!(["console.example.test"])
        );
        assert_eq!(body["trust_forwarded_for"], true);
        assert!(body.get("old_unreadable_document").is_none(), "{body}");
        assert!(body.get("old_document_missing").is_none(), "{body}");
    }

    #[tokio::test]
    async fn empty_lists_are_reported_and_not_audited_as_a_change() {
        let stored = serde_json::json!({
            "admin_gate": { "allowed_ips": [], "allowed_hosts": [], "trust_forwarded_for": false }
        });
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![settings_row(stored)]])
            .into_connection();
        let audit = RecordingAudit::default();
        assert_eq!(
            clear(&db, &audit).await.expect("clear"),
            Cleared::AlreadyEmpty
        );
        assert!(audit.entries.lock().expect("entries").is_empty());
    }

    #[tokio::test]
    async fn no_settings_row_is_reported_and_not_audited_as_a_change() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<temps_entities::settings::Model>::new()])
            .into_connection();
        let audit = RecordingAudit::default();
        assert_eq!(
            clear(&db, &audit).await.expect("clear"),
            Cleared::NoSettingsRow
        );
        assert!(audit.entries.lock().expect("entries").is_empty());
    }

    /// A running server keeps its last allowlist while the document is
    /// missing, so the clear writes explicit empty rules and records it.
    #[tokio::test]
    async fn a_missing_document_is_written_empty_and_audited() {
        let audit = RecordingAudit::default();
        assert_eq!(
            clear(&db_with(serde_json::json!({})), &audit)
                .await
                .expect("clear"),
            Cleared::MissingDocument
        );
        let entries = audit.entries.lock().expect("entries");
        assert_eq!(entries.len(), 1);
        let body: serde_json::Value = serde_json::from_str(&entries[0].3).expect("audit json");
        assert_eq!(body["old_document_missing"], true, "{body}");
        assert_eq!(body["old_allowed_ips"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn an_unreadable_document_is_replaced_and_kept_in_the_audit_record() {
        let audit = RecordingAudit::default();
        let stored = serde_json::json!({ "admin_gate": { "allowed_ips": "everyone" } });
        assert_eq!(
            clear(&db_with(stored), &audit).await.expect("clear"),
            Cleared::Unreadable
        );
        let entries = audit.entries.lock().expect("entries");
        let body: serde_json::Value = serde_json::from_str(&entries[0].3).expect("audit json");
        assert!(
            body["old_unreadable_document"]
                .as_str()
                .is_some_and(|raw| raw.contains("everyone")),
            "{body}"
        );
        assert_eq!(body["old_allowed_ips"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn a_failed_audit_write_does_not_fail_the_clear() {
        let audit = RecordingAudit {
            fail: true,
            ..Default::default()
        };
        let cleared = clear(&db_with(restricted()), &audit).await.expect("clear");
        assert!(matches!(cleared, Cleared::Rules { .. }));
    }

    #[tokio::test]
    async fn a_database_error_is_reported_and_nothing_is_audited() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".into())])
            .into_connection();
        let audit = RecordingAudit::default();
        let error = clear(&db, &audit).await.expect_err("must fail");
        assert!(error.to_string().contains("connection reset"), "{error}");
        assert!(audit.entries.lock().expect("entries").is_empty());
    }

    #[test]
    fn the_command_is_reachable_as_admin_gate_clear() {
        let cli = crate::Cli::try_parse_from([
            "temps",
            "admin-gate",
            "clear",
            "--database-url",
            "postgres://example.invalid/temps",
        ])
        .expect("parses");
        assert!(matches!(cli.command, crate::Commands::AdminGate(_)));
        // The bare group lists its subcommand rather than doing anything.
        assert!(crate::Cli::try_parse_from(["temps", "admin-gate"]).is_err());
    }
}
