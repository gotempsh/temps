// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whether this server's encryption key is the one the stored secrets were
//! encrypted with.
//!
//! A server also starts with the wrong `encryption_key` file: its secrets just
//! do not open. Such a key must not be recorded as the installation's own
//! ([`crate::data_keys::DataKeys::ensure_derivation_key`]), or the server would
//! refuse the right file once somebody puts it back.
//!
//! The key is judged once per start, before that start writes anything
//! ([`crate::data_keys::DataKeys::ensure_derivation_key`]), because a server
//! seals values on its own: the key of the cluster CA, the token of a
//! deployment. With the wrong key those, and whatever people save meanwhile,
//! would soon look like proof that it is the right one. So what people entered
//! decides first. A key that did not fit once never proves itself with values it
//! opens, only by none being left that it does not open; for another key, the
//! values from before that start decide as well
//! ([`crate::installation_key_doubt`]).

use std::sync::LazyLock;

use futures::TryStreamExt;
use sea_orm::{DatabaseBackend, DatabaseConnection, DbErr, Statement, StreamTrait};
use serde::{Deserialize, Serialize};
use temps_core::stored_encryption::{self, Binding, EncryptedColumn, Form, JsonField, Placement};
use temps_core::EncryptionService;

use crate::reencryption::{data_type, quoted, Filter};

/// Enough columns to recognise what does not open.
const NAMED_COLUMNS: usize = 5;

/// How much of a sealed value recognises it: more than its random nonce.
const FRAGMENT_LENGTH: usize = 48;

/// How many values of one column are remembered after a doubtful start.
const REMEMBERED_PER_COLUMN: usize = 20;

/// What says most about the key comes first, and decides alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Somebody typed it in, or asked for it to be made.
    Entered,
    /// Somebody typed it in, and an earlier release sealed it at a start
    /// without a look at the key.
    EnteredAndSealedLater,
    /// Temps made it, and it has to last.
    Made,
    /// Temps made it for something that is over soon, such as a deployment.
    MadeForOnce,
    /// Replaced every day, so after a day with the wrong key it opens with it.
    ReplacedDaily,
    /// An earlier release wrote it, and nothing reads, replaces or removes it
    /// any more.
    Unused,
}

const ORIGINS: [Origin; 6] = [
    Origin::Entered,
    Origin::EnteredAndSealedLater,
    Origin::Made,
    Origin::MadeForOnce,
    Origin::ReplacedDaily,
    Origin::Unused,
];

/// What a lost key takes away from people. As long as one of these does not
/// open, a key that once did not fit is not the right one.
const ENTERED: [Origin; 2] = [Origin::Entered, Origin::EnteredAndSealedLater];

/// The columns that are not [`Origin::Entered`].
const NOT_JUST_ENTERED: &[(&str, &str, Origin)] = &[
    (
        "project_agents",
        "mcp_servers_config",
        Origin::EnteredAndSealedLater,
    ),
    (
        "project_agents",
        "tools_config",
        Origin::EnteredAndSealedLater,
    ),
    (
        "project_mcp_definitions",
        "config",
        Origin::EnteredAndSealedLater,
    ),
    (
        "registry_logins",
        "password_encrypted",
        Origin::EnteredAndSealedLater,
    ),
    (
        "stateless_cloud_link_state",
        "ciphertext",
        Origin::EnteredAndSealedLater,
    ),
    ("users", "mfa_secret", Origin::EnteredAndSealedLater),
    ("domains", "private_key", Origin::Made),
    (
        "environment_postgres_logins",
        "password_encrypted",
        Origin::Made,
    ),
    (
        "external_service_tls",
        "private_key_encrypted",
        Origin::Made,
    ),
    ("gate_keys", "private_key_encrypted", Origin::Made),
    (
        "managed_service_certificate_authorities",
        "private_key_encrypted",
        Origin::Made,
    ),
    (
        "project_postgres_logins",
        "password_encrypted",
        Origin::Made,
    ),
    ("stateless_control_plane", "secret_verifier", Origin::Made),
    ("ai_pending_actions", "params", Origin::MadeForOnce),
    (
        "approval_requests",
        "request_body_encrypted",
        Origin::MadeForOnce,
    ),
    (
        "approval_requests",
        "sealed_details_encrypted",
        Origin::MadeForOnce,
    ),
    ("ci_build_executor", "config_encrypted", Origin::MadeForOnce),
    ("ci_builds", "executor_encrypted", Origin::MadeForOnce),
    ("ci_builds", "spec_encrypted", Origin::MadeForOnce),
    (
        "cli_login_sessions",
        "api_key_plaintext",
        Origin::MadeForOnce,
    ),
    ("deployment_jobs", "job_config", Origin::MadeForOnce),
    ("deployment_tokens", "encrypted_token", Origin::MadeForOnce),
    ("node_pairings", "secret_encrypted", Origin::MadeForOnce),
    (
        "restore_runs",
        "restored_login_encrypted",
        Origin::MadeForOnce,
    ),
    (
        "sandbox_access_authorities",
        "ca_key_encrypted",
        Origin::MadeForOnce,
    ),
    (
        "sandbox_access_authorities",
        "session_key_encrypted",
        Origin::MadeForOnce,
    ),
    (
        "sandbox_access_authorities",
        "snapshot_key_encrypted",
        Origin::MadeForOnce,
    ),
    ("tls_acme_certificates", "private_key", Origin::MadeForOnce),
    ("analytics_identity_salts", "salt", Origin::ReplacedDaily),
    (
        "workspace_sessions",
        "preview_password_encrypted",
        Origin::Unused,
    ),
];

/// The one section of a mixed document that is [`Origin::Made`]: the key of the
/// cluster CA.
const MADE_SETTINGS: (&str, &str, &str) = ("settings", "data", "multi_node");

/// `path` is where in a document the value is.
fn origin(column: &EncryptedColumn, path: &[&str]) -> Origin {
    let (table, name, section) = MADE_SETTINGS;
    if column.table == table && column.column == name && path.first() == Some(&section) {
        return Origin::Made;
    }
    NOT_JUST_ENTERED
        .iter()
        .find(|(table, name, _)| column.table == *table && column.column == *name)
        .map_or(Origin::Entered, |(_, _, origin)| *origin)
}

/// What the stored secrets say about an encryption key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvidence {
    /// There are none yet.
    NothingStored,
    /// It opens most of those that show it.
    Opens,
    /// It opens none. `columns` has some of those it was tried on.
    OpensNone { tried: usize, columns: Vec<String> },
    /// It opens half of them or fewer, or did not fit at an earlier start and
    /// still does not open all. `columns` has some of those that do not open.
    OpensTooFew {
        opened: usize,
        tried: usize,
        columns: Vec<String>,
    },
    /// All there are open only together with something their owner knows, or with
    /// a data key, so they say nothing about the key.
    CannotTell,
}

/// Stored secrets, recognised later by how they start. Not the secrets: these
/// are the first characters of their encrypted form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RememberedValues {
    pub table: String,
    pub column: String,
    pub starts: Vec<String>,
}

/// The answer, and what a start that does not trust the key has to remember.
pub(crate) struct Judgement {
    pub evidence: KeyEvidence,
    /// `None` when it rests on the values already remembered.
    pub remember: Option<Vec<RememberedValues>>,
    /// The values that were remembered when the key was judged.
    pub remembered: Vec<RememberedValues>,
}

#[derive(Default)]
struct Tally {
    opened: usize,
    tried: usize,
    columns: Vec<String>,
}

impl Tally {
    /// A single leftover of an earlier key must not count against a server
    /// that opens the rest, nor a single value it made itself count for it.
    fn evidence(&self) -> KeyEvidence {
        if self.opened * 2 > self.tried {
            KeyEvidence::Opens
        } else {
            self.doubtful()
        }
    }

    fn doubtful(&self) -> KeyEvidence {
        let columns = self.columns.clone();
        if self.opened == 0 {
            KeyEvidence::OpensNone {
                tried: self.tried,
                columns,
            }
        } else {
            KeyEvidence::OpensTooFew {
                opened: self.opened,
                tried: self.tried,
                columns,
            }
        }
    }

    fn add(&mut self, other: Self) {
        self.opened += other.opened;
        self.tried += other.tried;
        self.columns.extend(other.columns);
        self.columns.truncate(NAMED_COLUMNS);
    }
}

/// Try `encryption`'s key on the stored secrets.
pub async fn try_installation_key(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<KeyEvidence, DbErr> {
    Ok(judge(db, encryption).await?.evidence)
}

pub(crate) async fn judge(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<Judgement, DbErr> {
    let doubt = crate::installation_key_doubt::before(db).await?;
    let judgement = judge_after(db, encryption, doubt.as_ref()).await?;
    Ok(Judgement {
        remembered: doubt.map(|doubt| doubt.values).unwrap_or_default(),
        ..judgement
    })
}

async fn judge_after(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    doubt: Option<&crate::installation_key_doubt::Before>,
) -> Result<Judgement, DbErr> {
    if let Some(doubt) = doubt {
        let own = crate::installation_key_doubt::own_key(encryption);
        if doubt.key_refs.contains(&own) {
            return judge_doubted(db, encryption, &doubt.values).await;
        }
    }
    let of_all = judge_by(db, encryption, None).await?;
    if of_all != Some(KeyEvidence::Opens) {
        if let Some(doubt) = doubt {
            // A key that did not fit can have sealed most of what there is now.
            if let Some(of_before) = judge_by(db, encryption, Some(&doubt.values)).await? {
                let evidence = match of_before {
                    KeyEvidence::Opens => KeyEvidence::Opens,
                    doubtful => of_all.unwrap_or(doubtful),
                };
                return Ok(Judgement {
                    evidence,
                    remember: None,
                    remembered: Vec::new(),
                });
            }
        }
    }
    let evidence = match of_all {
        Some(evidence) => evidence,
        None if holds_others(db).await? => KeyEvidence::CannotTell,
        None => KeyEvidence::NothingStored,
    };
    judgement(db, encryption, evidence).await
}

async fn judgement(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    evidence: KeyEvidence,
) -> Result<Judgement, DbErr> {
    let remember = match evidence {
        KeyEvidence::OpensNone { .. } | KeyEvidence::OpensTooFew { .. } => {
            values_to_remember(db, encryption).await?
        }
        KeyEvidence::NothingStored | KeyEvidence::Opens | KeyEvidence::CannotTell => Vec::new(),
    };
    Ok(Judgement {
        evidence,
        remember: Some(remember),
        remembered: Vec::new(),
    })
}

/// For a key that did not fit at an earlier start. It may have sealed any value
/// it opens since then, so those say nothing, however many there are. It is the
/// right one once nothing is left that it does not open: of what was entered,
/// or where nothing was, of the first origin there is, and of the values from
/// before it.
async fn judge_doubted(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    before: &[RememberedValues],
) -> Result<Judgement, DbErr> {
    let mut found = Tally::default();
    for wanted in ENTERED {
        found.add(tally(db, encryption, wanted, None).await?);
    }
    // Taken before anything Temps makes is counted: it does that with this key
    // as well.
    let entered = found.tried > 0;
    let mut one_is_left = false;
    for wanted in ORIGINS {
        let of_before = tally(db, encryption, wanted, Some(before)).await?;
        one_is_left |= of_before.tried > 0;
        // Nobody can enter or delete an unused one.
        let given_up = wanted == Origin::Unused && entered;
        if ENTERED.contains(&wanted) || given_up {
            continue;
        }
        // Not all of them are remembered.
        let decided = tried_columns(wanted).any(|column| {
            before
                .iter()
                .any(|seen| seen.table == column.table && seen.column == column.column)
        });
        let all_count = found.tried == 0 || (decided && !entered);
        found.add(if all_count {
            tally(db, encryption, wanted, None).await?
        } else {
            of_before
        });
    }
    if found.opened == found.tried {
        let evidence = if found.tried > 0 {
            KeyEvidence::Opens
        } else {
            KeyEvidence::NothingStored
        };
        return judgement(db, encryption, evidence).await;
    }
    let evidence = found.doubtful();
    if one_is_left {
        return Ok(Judgement {
            evidence,
            remember: None,
            remembered: Vec::new(),
        });
    }
    judgement(db, encryption, evidence).await
}

/// Whether there are secrets that say nothing about the key: they open together
/// with something their owner knows, or with a data key.
async fn holds_others(db: &DatabaseConnection) -> Result<bool, DbErr> {
    for column in stored_encryption::columns() {
        let Some(rows) = rows_with_secrets(db, column, &[]).await? else {
            continue;
        };
        let mut found = db.stream(rows).await?;
        while let Some(row) = found.try_next().await? {
            if column.binding != Binding::KeyOnly {
                return Ok(true);
            }
            let stored = row.try_get::<String>("", "stored")?;
            let is_other = |(secret, _): &(String, Form)| has_data_key_form(secret);
            if ORIGINS
                .iter()
                .any(|wanted| secrets_in(column, *wanted, &stored).iter().any(is_other))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// A few values the key does not open, of each column that was entered, or
/// where there are none, of the first origin that has some. Never one it opens:
/// a key that did not fit before may have sealed that itself, and it would
/// speak against the right one.
async fn values_to_remember(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
) -> Result<Vec<RememberedValues>, DbErr> {
    let mut values = Vec::new();
    for wanted in ORIGINS {
        if !values.is_empty() && !ENTERED.contains(&wanted) {
            break;
        }
        for column in tried_columns(wanted) {
            let starts = unopened_in(db, encryption, column, wanted).await?;
            if !starts.is_empty() {
                values.push(RememberedValues {
                    table: column.table.to_string(),
                    column: column.column.to_string(),
                    starts,
                });
            }
        }
    }
    Ok(values)
}

/// How up to [`REMEMBERED_PER_COLUMN`] values start that the key does not open.
async fn unopened_in(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    column: &EncryptedColumn,
    wanted: Origin,
) -> Result<Vec<String>, DbErr> {
    let mut starts = Vec::new();
    let Some(rows) = rows_with_secrets(db, column, &[]).await? else {
        return Ok(starts);
    };
    let mut found = db.stream(rows).await?;
    while let Some(row) = found.try_next().await? {
        for (secret, form) in secrets_in(column, wanted, &row.try_get::<String>("", "stored")?) {
            // One that may be plain must not be copied.
            if form == Form::SealedOrPlain || opens(encryption, &secret, form) != Some(false) {
                continue;
            }
            starts.push(secret.chars().take(FRAGMENT_LENGTH).collect());
            if starts.len() == REMEMBERED_PER_COLUMN {
                return Ok(starts);
            }
        }
    }
    Ok(starts)
}

/// The columns with values of that origin that the key alone opens.
fn tried_columns(wanted: Origin) -> impl Iterator<Item = &'static EncryptedColumn> {
    stored_encryption::columns()
        .into_iter()
        .filter(|column| column.binding == Binding::KeyOnly)
        .filter(move |column| has_origin(column, wanted))
}

/// `None` when there is no value to go by. With `only`, no other value counts.
async fn judge_by(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    only: Option<&[RememberedValues]>,
) -> Result<Option<KeyEvidence>, DbErr> {
    for wanted in ORIGINS {
        let found = tally(db, encryption, wanted, only).await?;
        if found.tried > 0 {
            return Ok(Some(found.evidence()));
        }
    }
    Ok(None)
}

async fn tally(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    wanted: Origin,
    only: Option<&[RememberedValues]>,
) -> Result<Tally, DbErr> {
    let mut tally = Tally::default();
    for column in tried_columns(wanted) {
        let starts = match only {
            None => &[][..],
            Some(values) => {
                let of_column = values
                    .iter()
                    .find(|seen| seen.table == column.table && seen.column == column.column);
                match of_column {
                    Some(seen) => &seen.starts,
                    None => continue,
                }
            }
        };
        try_column(db, encryption, column, wanted, starts, &mut tally).await?;
    }
    Ok(tally)
}

/// With `starts`, only the values that start with one of these.
async fn try_column(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    column: &EncryptedColumn,
    wanted: Origin,
    starts: &[String],
    tally: &mut Tally,
) -> Result<(), DbErr> {
    let mut does_not_open = false;
    let Some(rows) = rows_with_secrets(db, column, starts).await? else {
        return Ok(());
    };
    // Streamed: there can be more of them than fit in memory.
    let mut found = db.stream(rows).await?;
    while let Some(row) = found.try_next().await? {
        for (secret, form) in secrets_in(column, wanted, &row.try_get::<String>("", "stored")?) {
            if !starts.is_empty() && !starts.iter().any(|start| secret.starts_with(start)) {
                continue;
            }
            let Some(opens) = opens(encryption, &secret, form) else {
                continue;
            };
            tally.tried += 1;
            tally.opened += usize::from(opens);
            does_not_open |= !opens;
        }
    }
    if does_not_open && tally.columns.len() < NAMED_COLUMNS {
        tally
            .columns
            .push(format!("{}.{}", column.table, column.column));
    }
    Ok(())
}

/// Whether the key opens `secret`, and finds no other encrypted value in it: an
/// earlier release that started with the wrong key could encrypt a value a
/// second time, and that key opens the outside.
///
/// `None` for one that says nothing about the key: it does not open and may be
/// plain, or a data key sealed it. A release from before data keys takes the
/// latter for plain and encrypts it with whatever key it has.
fn opens(encryption: &EncryptionService, secret: &str, form: Form) -> Option<bool> {
    if has_data_key_form(secret) {
        return None;
    }
    let Ok(opened) = encryption.decrypt(secret) else {
        return (form != Form::SealedOrPlain).then_some(false);
    };
    let marker = MARKERS
        .iter()
        .find(|marker| opened.starts_with(marker.as_bytes()));
    let inner = &opened[marker.map_or(0, |marker| marker.len())..];
    if std::str::from_utf8(inner).is_ok_and(has_data_key_form) {
        return None;
    }
    Some(marker.is_none())
}

/// Whether a data key sealed it, also when it is damaged.
fn has_data_key_form(secret: &str) -> bool {
    !matches!(EncryptionService::data_key_of(secret), Ok(None))
}

/// How encrypted values that carry a marker start. Asked for every value.
static MARKERS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut markers = Vec::new();
    let mut add = |form| {
        if let Form::Marked(marker) = form {
            if !markers.contains(&marker) {
                markers.push(marker);
            }
        }
    };
    for column in stored_encryption::columns() {
        match column.placement {
            Placement::Whole(form) => add(form),
            Placement::WhenTrue(_) => {}
            Placement::Json(fields) => fields.iter().for_each(|field| add(field.form)),
        }
    }
    markers
});

/// Whether some value of the column can be of that origin.
fn has_origin(column: &EncryptedColumn, wanted: Origin) -> bool {
    match column.placement {
        Placement::Whole(_) | Placement::WhenTrue(_) => origin(column, &[]) == wanted,
        Placement::Json(fields) => fields
            .iter()
            .any(|field| origin(column, field.path) == wanted),
    }
}

/// Rows whose `column` can hold a secret. Which value in a document is one is
/// decided by [`secrets_in`]. With `starts`, only rows that contain one of them.
/// `None` when the column is not there: a program outside core makes its tables
/// after this.
async fn rows_with_secrets(
    db: &DatabaseConnection,
    column: &EncryptedColumn,
    starts: &[String],
) -> Result<Option<Statement>, DbErr> {
    let Some(Filter {
        sql: mut condition,
        mut values,
    }) = Filter::new(column, None)
    else {
        return Ok(None);
    };
    if data_type(db, column).await?.is_none() {
        return Ok(None);
    }
    let name = quoted(column.column);
    if !starts.is_empty() {
        let contained = starts
            .iter()
            .map(|start| {
                values.push(start.as_str().into());
                format!("position(${} in {name}::text) > 0", values.len())
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        condition = format!("({condition}) AND ({contained})");
    }
    Ok(Some(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            "SELECT {name}::text AS stored FROM {} WHERE {condition}",
            quoted(column.table)
        ),
        values,
    )))
}

/// The secrets of one origin in a stored value, without their markers.
fn secrets_in(column: &EncryptedColumn, wanted: Origin, stored: &str) -> Vec<(String, Form)> {
    match column.placement {
        Placement::Whole(form) => form
            .sealed_part(stored)
            .map(|secret| (secret.to_string(), form))
            .into_iter()
            .collect(),
        Placement::WhenTrue(_) => vec![(stored.to_string(), Form::Sealed)],
        Placement::Json(fields) => {
            let Ok(document) = serde_json::from_str(stored) else {
                return Vec::new();
            };
            fields
                .iter()
                .filter(|field: &&JsonField| origin(column, field.path) == wanted)
                .flat_map(|field| {
                    field
                        .sealed(&document)
                        .into_iter()
                        .map(|secret| (secret.to_string(), field.form))
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests;
