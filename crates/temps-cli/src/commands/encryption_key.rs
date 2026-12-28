// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps encryption-key keep`: keep this server's encryption key although it
//! does not open the stored secrets, because the original one is lost.
//!
//! The console has the same button, for an administrator with a second factor.
//! Second factors are stored secrets too, so with a key that does not fit none
//! can be checked. Whoever can run this command already holds the key file and
//! the database credentials. The audit entry is part of the decision.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Subcommand};
use colored::Colorize;
use sea_orm::DatabaseConnection;
use serde::Serialize;
use temps_audit::AuditService;
use temps_config::data_keys::keep::{KeepKeyError, KeptKey};
use temps_config::data_keys::DataKeys;
use temps_config_handlers::encryption_key::keep::ENCRYPTION_KEY_KEPT;
use temps_core::AuditOperation;

use super::recovery::{audit_logger, DatabaseArgs, HOST_USER_AGENT};

#[derive(Args)]
pub struct EncryptionKeyCommand {
    #[command(subcommand)]
    command: EncryptionKeySubcommand,
}

#[derive(Subcommand)]
enum EncryptionKeySubcommand {
    /// Keep this server's encryption key although it does not open the stored
    /// secrets, because the original key is lost
    Keep(KeepArgs),
}

#[derive(Args)]
struct KeepArgs {
    #[command(flatten)]
    database: DatabaseArgs,

    /// Data directory of the server, with its encryption_key file.
    /// When unset, the installed `temps serve` service's is used.
    #[arg(long, env = "TEMPS_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Keep the key with this fingerprint without asking. The command shows the
    /// fingerprint when it runs without this
    #[arg(long, value_name = "FINGERPRINT")]
    confirm: Option<String>,
}

/// It has no actor: nobody was signed in.
#[derive(Serialize)]
struct EncryptionKeyKeptFromHostAudit {
    source: &'static str,
    key: String,
    secrets_opened: i32,
    secrets_tried: i32,
    unopened: Vec<String>,
    not_judged: Vec<String>,
}

impl AuditOperation for EncryptionKeyKeptFromHostAudit {
    fn operation_type(&self) -> String {
        ENCRYPTION_KEY_KEPT.to_string()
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
        temps_core::serialize_audit_operation(self)
    }
}

/// What the operator reads before they decide.
fn facts(key: &KeptKey, origin: &str) -> String {
    let mut text = format!(
        "This is about the encryption key {origin}.\nFingerprint: {}\nIt opens {} of the {} \
         stored secrets it was tried on.",
        key.key_ref, key.secrets_opened, key.secrets_tried
    );
    if !key.unopened.is_empty() {
        text.push_str(&format!(
            "\nIt does not open some in: {}",
            key.unopened.join(", ")
        ));
    }
    if !key.not_judged.is_empty() {
        text.push_str(&format!(
            "\nSome cannot be judged in: {}",
            key.not_judged.join(", ")
        ));
    }
    text.push_str(
        "\n\nIf another encryption_key file belongs to this installation and you still have it, \
         put it back and restart Temps instead: then nothing is lost.\n\nIf you keep this key:\n\
         - Secrets it does not open stay unreadable and have to be entered again.\n\
         - Temps will not start with another encryption_key file any more.\n\
         - This cannot be undone.",
    );
    text
}

/// The key to keep, or `None` when the operator does not say yes. Without a
/// `terminal` nobody can be asked, so the fingerprint has to be named.
fn decision(
    confirm: Option<String>,
    shown: &str,
    terminal: Option<&mut dyn BufRead>,
    question: &mut impl Write,
) -> anyhow::Result<Option<String>> {
    if confirm.is_some() {
        return Ok(confirm);
    }
    let Some(terminal) = terminal else {
        anyhow::bail!(
            "Nothing was changed. To keep the key without being asked, add --confirm {shown}"
        );
    };
    write!(question, "Keep this key? Type yes to keep it: ")?;
    question.flush()?;
    let mut answer = String::new();
    terminal.read_line(&mut answer)?;
    let yes = answer.trim().eq_ignore_ascii_case("yes");
    Ok(yes.then(|| shown.to_string()))
}

fn explain(error: KeepKeyError) -> anyhow::Error {
    anyhow::anyhow!("The encryption key was not kept: {error}")
}

/// Keep the key named `seen`, with the audit entry.
async fn keep(keys: &DataKeys, audit: Arc<AuditService>, seen: &str) -> anyhow::Result<()> {
    let origin = audit.resolve_origin(ENCRYPTION_KEY_KEPT, None).await;
    let writer = audit.clone();
    let recorded = keys
        .keep_key(seen, move |kept, transaction| {
            Box::pin(async move {
                let entry = EncryptionKeyKeptFromHostAudit {
                    source: "temps encryption-key keep",
                    key: kept.key_ref,
                    secrets_opened: kept.secrets_opened,
                    secrets_tried: kept.secrets_tried,
                    unopened: kept.unopened,
                    not_judged: kept.not_judged,
                };
                writer.insert_audit_log(origin, &entry, transaction).await
            })
        })
        .await
        .map_err(explain)?;
    audit.publish(recorded);
    Ok(())
}

impl KeepArgs {
    async fn run(self) -> anyhow::Result<()> {
        let database = crate::database_url_source::resolve_database_url(
            self.database.database_url.as_deref(),
            crate::database_url_source::UrlDiscovery::InstalledService,
        )?;
        database.announce_discovery();
        let data_dir = crate::server_secrets::data_dir(self.data_dir, &database)?;
        let key = crate::server_secrets::encryption_key(&data_dir, &database).await?;
        let origin = key.origin().to_string();
        let encryption = Arc::new(key.into_encryption()?);
        let provider = crate::key_providers::chosen(&data_dir)?
            .build(&encryption)
            .await?;
        let db: Arc<DatabaseConnection> =
            temps_schema::establish_connection(database.url()).await?;
        let keys = DataKeys::new(db.clone(), encryption, provider);

        let key = keys.key_in_doubt().await.map_err(explain)?;
        println!("{}\n", facts(&key, &origin));
        let mut stdin = std::io::stdin().lock();
        let terminal: Option<&mut dyn BufRead> = if stdin.is_terminal() {
            Some(&mut stdin)
        } else {
            None
        };
        let Some(seen) = decision(self.confirm, &key.key_ref, terminal, &mut std::io::stdout())?
        else {
            println!("Nothing was changed.");
            return Ok(());
        };
        keep(&keys, Arc::new(audit_logger(db)), &seen).await?;
        println!(
            "{}",
            "✅ The key is on record as the one of this installation.".bright_green()
        );
        println!(
            "Running servers with this key save secrets again within seconds. Enter the secrets \
             that do not open again."
        );
        println!(
            "Second factors can be among them. To sign in without yours: temps \
             reset-admin-password --clear-mfa"
        );
        Ok(())
    }
}

impl EncryptionKeyCommand {
    pub fn execute(self) -> anyhow::Result<()> {
        match self.command {
            EncryptionKeySubcommand::Keep(args) => {
                tokio::runtime::Runtime::new()?.block_on(args.run())
            }
        }
    }
}

#[cfg(test)]
mod tests;
