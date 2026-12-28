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
//! ([`crate::data_keys::DataKeys::ensure_derivation_key`]), by one rule:
//!
//! - **It is the right one** when it opens every stored value, or none is stored.
//! - **Everything else is unclear.** Nothing is recorded, and an administrator is
//!   told ([`crate::installation_key_doubt`]).
//!
//! There is one tolerance. What Temps made for something that is over, or what no
//! release uses any more ([`Origin::Leftover`]), and values that cannot be judged
//! are no reason for a doubt when all else opens, and something a person entered
//! is among it.
//!
//! An unclear key stays unclear, whatever is saved with it: a server seals values
//! on its own, and people save some, so after a while a wrong key opens a lot. Only
//! a person decides for it ([`crate::data_keys::keep`]). Another key is judged by
//! what there was before the first doubtful start, so the original file settles it.

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::TryStreamExt;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, StreamTrait,
};
use serde::{Deserialize, Serialize};
use temps_core::stored_encryption::{
    columns, Binding, EncryptedColumn, Form, JsonField, Placement,
};
use temps_core::EncryptionService;

use crate::reencryption::{data_type, looks_sealed, quoted, Filter};
use crate::stored_values_check::PROJECT_KEY_PREFIX;

/// Enough columns to recognise what does not open.
const NAMED_COLUMNS: usize = 5;

/// The part of a sealed value that recognises it: its random nonce, and nothing of
/// what is in it.
pub(crate) const NONCE_LENGTH: usize = 16;

/// How many values are remembered after a doubtful start, some 400 kB. With more
/// there, none is, and another key has to open them all.
const REMEMBERED: usize = 20_000;

/// Who sealed a value, and what for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Somebody typed it in, or asked for it to be made.
    Entered,
    /// Temps made it, and it lasts: a certificate, a workflow's data.
    Lasting,
    /// Temps made it for something that is over soon, such as a deployment or a
    /// day, or an earlier release wrote it and nothing reads it any more. Nobody
    /// can enter it again.
    Leftover,
}

/// The columns that are not [`Origin::Entered`].
const NOT_JUST_ENTERED: &[(&str, &str, Origin)] = &[
    ("domains", "private_key", Origin::Lasting),
    (
        "environment_postgres_logins",
        "password_encrypted",
        Origin::Lasting,
    ),
    (
        "external_service_tls",
        "private_key_encrypted",
        Origin::Lasting,
    ),
    ("gate_keys", "private_key_encrypted", Origin::Lasting),
    (
        "managed_service_certificate_authorities",
        "private_key_encrypted",
        Origin::Lasting,
    ),
    (
        "project_postgres_logins",
        "password_encrypted",
        Origin::Lasting,
    ),
    (
        "stateless_control_plane",
        "secret_verifier",
        Origin::Lasting,
    ),
    ("ai_pending_actions", "params", Origin::Leftover),
    (
        "approval_requests",
        "request_body_encrypted",
        Origin::Leftover,
    ),
    (
        "approval_requests",
        "sealed_details_encrypted",
        Origin::Leftover,
    ),
    ("ci_build_executor", "config_encrypted", Origin::Leftover),
    ("ci_builds", "executor_encrypted", Origin::Leftover),
    ("ci_builds", "spec_encrypted", Origin::Leftover),
    ("cli_login_sessions", "api_key_plaintext", Origin::Leftover),
    ("deployment_jobs", "job_config", Origin::Leftover),
    ("deployment_tokens", "encrypted_token", Origin::Leftover),
    ("node_pairings", "secret_encrypted", Origin::Leftover),
    ("restore_runs", "restored_login_encrypted", Origin::Leftover),
    (
        "sandbox_access_authorities",
        "ca_key_encrypted",
        Origin::Leftover,
    ),
    (
        "sandbox_access_authorities",
        "session_key_encrypted",
        Origin::Leftover,
    ),
    (
        "sandbox_access_authorities",
        "snapshot_key_encrypted",
        Origin::Leftover,
    ),
    ("tls_acme_certificates", "private_key", Origin::Leftover),
    ("analytics_identity_salts", "salt", Origin::Leftover),
    ("workflow_events", "payload_encrypted", Origin::Lasting),
    ("workflow_project_keys", "wrapped_key", Origin::Lasting),
    ("workflow_runs", "error_encrypted", Origin::Lasting),
    ("workflow_runs", "input_encrypted", Origin::Lasting),
    ("workflow_runs", "output_encrypted", Origin::Lasting),
    ("workflow_steps", "error_encrypted", Origin::Lasting),
    ("workflow_steps", "result_encrypted", Origin::Lasting),
    (
        "workspace_sessions",
        "preview_password_encrypted",
        Origin::Leftover,
    ),
];

/// Messages of a development session, gone within minutes. They say nothing.
const NOT_TRIED: &[(&str, &str)] = &[
    ("workflow_dev_requests", "request_encrypted"),
    ("workflow_dev_requests", "response_encrypted"),
];

/// What a value of the column is sealed with besides the key, as SQL over the row.
/// Its owner seals it, and has a test that compares the two.
fn associated_data(column: &EncryptedColumn) -> Option<String> {
    match column.binding {
        Binding::KeyOnly => None,
        // As `project_key_binding` puts it together.
        Binding::ProjectKey => {
            let table = quoted(column.table);
            Some(format!(
                "'temps/project-data-key/v1/' || {table}.project_id || '/' || {table}.id"
            ))
        }
        Binding::Row(sql) => Some(sql.to_string()),
    }
}

/// The one section of a mixed document that is [`Origin::Lasting`]: the key of the
/// cluster CA.
const MADE_SETTINGS: (&str, &str, &str) = ("settings", "data", "multi_node");

/// `path` is where in a document the value is.
fn origin(column: &EncryptedColumn, path: &[&str]) -> Origin {
    let (table, name, section) = MADE_SETTINGS;
    if column.table == table && column.column == name && path.first() == Some(&section) {
        return Origin::Lasting;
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
    /// It opens them.
    Opens,
    /// It does not open some, or did not at an earlier start.
    Unclear(Unclear),
}

/// Why a key is not known to be the right one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unclear {
    pub opened: usize,
    pub tried: usize,
    /// Some of the columns with values it does not open.
    pub columns: Vec<String>,
    /// Some of the places with values nobody can judge: they may be plain, or are
    /// outside the database.
    pub not_judged: Vec<String>,
}

/// Stored secrets, recognised later by their nonces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RememberedValues {
    pub table: String,
    pub column: String,
    pub starts: Vec<String>,
}

/// The answer, and what a start that does not trust the key has to remember.
pub(crate) struct Judgement {
    pub evidence: KeyEvidence,
    /// People entered secrets, and it opens none of them.
    pub opens_none_entered: bool,
    /// Every value there is that was judged, or `None` when there are too many.
    pub values: Option<Vec<RememberedValues>>,
}

#[derive(Default)]
struct Count {
    opened: usize,
    tried: usize,
    columns: Vec<String>,
}

impl Count {
    fn all_open(&self) -> bool {
        self.opened == self.tried
    }
}

/// How a value's text says it was sealed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    /// By the installation's key.
    Sealed,
    /// It was not, and need not be.
    Plain,
    /// It should be and is not, or a data key sealed it.
    Other,
}

/// What is found while all values are tried.
#[derive(Default)]
struct Found {
    entered: Count,
    lasting: Count,
    leftovers: Count,
    not_judged: Vec<String>,
    /// Another key may have sealed them since the doubt began, so they say nothing.
    since: usize,
    /// Some of those were entered by people.
    entered_since: bool,
    opens_something: bool,
    seen: Vec<RememberedValues>,
    seen_count: usize,
}

impl Found {
    fn of(&mut self, origin: Origin) -> &mut Count {
        match origin {
            Origin::Entered => &mut self.entered,
            Origin::Lasting => &mut self.lasting,
            Origin::Leftover => &mut self.leftovers,
        }
    }

    fn not_judged(&mut self, place: String) {
        if self.not_judged.len() < NAMED_COLUMNS && !self.not_judged.contains(&place) {
            self.not_judged.push(place);
        }
    }

    fn remember(&mut self, column: &EncryptedColumn, nonce: &str) {
        self.seen_count += 1;
        if self.seen_count > REMEMBERED {
            self.seen.clear();
            return;
        }
        match self.seen.last_mut() {
            Some(seen) if seen.table == column.table && seen.column == column.column => {
                seen.starts.push(nonce.to_string());
            }
            _ => self.seen.push(RememberedValues {
                table: column.table.to_string(),
                column: column.column.to_string(),
                starts: vec![nonce.to_string()],
            }),
        }
    }

    fn is_nothing(&self) -> bool {
        let tried = self.entered.tried + self.lasting.tried + self.leftovers.tried;
        tried == 0 && self.since == 0 && self.not_judged.is_empty() && !self.opens_something
    }

    /// Whether it is the right key, going by nothing but these values.
    fn is_clear(&self) -> bool {
        let nothing_is_left = self.leftovers.all_open() && self.not_judged.is_empty();
        self.entered.all_open()
            && self.lasting.all_open()
            && (nothing_is_left || self.entered.opened > 0)
    }

    fn unclear(self) -> Unclear {
        let counts = [self.entered, self.lasting, self.leftovers];
        Unclear {
            opened: counts.iter().map(|count| count.opened).sum(),
            tried: counts.iter().map(|count| count.tried).sum(),
            columns: counts
                .into_iter()
                .flat_map(|count| count.columns)
                .take(NAMED_COLUMNS)
                .collect(),
            not_judged: self.not_judged,
        }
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
    let own = crate::installation_key_doubt::own_key(encryption);
    let is_doubted = doubt
        .as_ref()
        .is_some_and(|doubt| doubt.key_refs.contains(&own));
    // What was there when another key did not fit.
    let before = doubt.filter(|_| !is_doubted).map(|doubt| doubt.values);
    let mut found = look_at_all(db, encryption, before.as_ref().and_then(Option::as_ref)).await?;
    if some_are_only_in_blob_storage(db).await? {
        found.not_judged("workflow_runs (blob storage)".to_string());
    }

    let is_clear = found.is_clear() && !is_doubted && (before.is_none() || found.opens_something);
    // What was entered since is no evidence, but it is there, and does not open.
    let some_entered = found.entered.tried > 0 || found.entered_since;
    let opens_none_entered = some_entered && found.entered.opened == 0;
    let values = (found.seen_count <= REMEMBERED).then(|| std::mem::take(&mut found.seen));
    Ok(Judgement {
        evidence: if found.is_nothing() {
            KeyEvidence::NothingStored
        } else if is_clear {
            KeyEvidence::Opens
        } else {
            KeyEvidence::Unclear(found.unclear())
        },
        opens_none_entered,
        values,
    })
}

/// Whether there are payloads in blob storage that no project's key sealed. No
/// server looks there before it knows its key.
async fn some_are_only_in_blob_storage(db: &DatabaseConnection) -> Result<bool, DbErr> {
    let found = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM workflow_runs r WHERE r.has_blob_payloads AND NOT \
             EXISTS (SELECT 1 FROM workflow_project_keys k WHERE k.project_id = r.project_id)) \
             AS found",
        ))
        .await?;
    found.map_or(Ok(false), |row| row.try_get("", "found"))
}

/// Try every value. One that does not open says nothing when `before` is given
/// and does not have it.
async fn look_at_all(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    before: Option<&HashSet<ValueId>>,
) -> Result<Found, DbErr> {
    let mut found = Found::default();
    for column in columns()
        .into_iter()
        .filter(|column| !NOT_TRIED.contains(&(column.table, column.column)))
    {
        // A program outside core makes its tables after this.
        if data_type(db, column).await?.is_none() {
            continue;
        }
        let Some(rows) = rows_with_secrets(column) else {
            continue;
        };
        // Streamed: there can be more of them than fit in memory.
        let mut rows = db.stream(rows).await?;
        while let Some(row) = rows.try_next().await? {
            let associated: Option<String> = row.try_get("", "associated")?;
            for secret in secrets_in(column, &row.try_get::<String>("", "stored")?) {
                look_at(
                    encryption,
                    column,
                    &secret,
                    associated.as_deref(),
                    before,
                    &mut found,
                );
            }
        }
    }
    Ok(found)
}

fn look_at(
    encryption: &EncryptionService,
    column: &EncryptedColumn,
    secret: &Secret,
    associated: Option<&str>,
    before: Option<&HashSet<ValueId>>,
    found: &mut Found,
) {
    let name = || format!("{}.{}", column.table, column.column);
    let may_be_plain = secret.form == Form::SealedOrPlain;
    match look(&secret.text) {
        Look::Sealed => {}
        Look::Plain if may_be_plain => return,
        Look::Plain | Look::Other => return found.not_judged(name()),
    }
    // Its row is gone, so nobody knows what it was sealed with besides the key.
    if associated.is_none() && column.binding != Binding::KeyOnly {
        return found.not_judged(name());
    }
    let Some(opens) = opens(encryption, &secret.text, associated) else {
        return found.not_judged(name());
    };
    found.opens_something |= opens;
    if may_be_plain {
        if !opens {
            found.not_judged(name());
        }
        return;
    }
    let nonce: String = secret.text.chars().take(NONCE_LENGTH).collect();
    let id = (column.table.to_string(), column.column.to_string(), nonce);
    if !opens && before.is_some_and(|before| !before.contains(&id)) {
        found.since += 1;
        found.entered_since |= secret.origin == Origin::Entered;
        return;
    }
    found.remember(column, &id.2);
    let count = found.of(secret.origin);
    count.tried += 1;
    count.opened += usize::from(opens);
    if !opens && count.columns.len() < NAMED_COLUMNS && !count.columns.contains(&name()) {
        count.columns.push(name());
    }
}

/// Table, column and nonce of a stored value.
pub(crate) type ValueId = (String, String, String);

/// A sealed value is random bytes in base64, so it has letters of both cases. A
/// token in another form was never sealed, also one that only starts like a value of
/// a data key, and none that is in this one can be told from a sealed value.
fn look(text: &str) -> Look {
    if EncryptionService::is_sealed_with_data_key(text) {
        return Look::Other;
    }
    let has = |case: fn(&u8) -> bool| text.as_bytes().iter().any(case);
    if looks_sealed(text) && has(u8::is_ascii_lowercase) && has(u8::is_ascii_uppercase) {
        Look::Sealed
    } else {
        Look::Plain
    }
}

/// Whether the key opens `secret`, and finds no other encrypted value in it: an
/// earlier release that started with the wrong key could encrypt a value a
/// second time, and that key opens the outside. A text that somebody entered can
/// start like one, so it has to look like one as a whole.
///
/// `None` when there is a value of a data key in it: a release from before data keys
/// takes such a value for plain and encrypts it with whatever key it has, so that
/// it opens says nothing.
fn opens(encryption: &EncryptionService, secret: &str, associated: Option<&str>) -> Option<bool> {
    let opened = match associated {
        Some(data) => encryption.decrypt_with_aad(secret, data.as_bytes()),
        None => encryption.decrypt(secret),
    };
    let Ok(opened) = opened.map(zeroize::Zeroizing::new) else {
        return Some(false);
    };
    let Ok(text) = std::str::from_utf8(&opened) else {
        return Some(true);
    };
    let inner = MARKERS.iter().find_map(|marker| text.strip_prefix(marker));
    if EncryptionService::is_sealed_with_data_key(inner.unwrap_or(text)) {
        return None;
    }
    Some(!inner.is_some_and(looks_sealed))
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
    for column in columns() {
        match column.placement {
            Placement::Whole(form) => add(form),
            Placement::WhenTrue(_) => {}
            Placement::Json(fields) => fields.iter().for_each(|field| add(field.form)),
        }
    }
    markers
});

/// Rows whose `column` can hold a secret this key sealed. Which value in a document
/// is one is decided by [`secrets_in`].
fn rows_with_secrets(column: &EncryptedColumn) -> Option<Statement> {
    let Filter {
        sql: mut condition,
        mut values,
    } = Filter::new(column, None)?;
    let name = quoted(column.column);
    let associated = associated_data(column).unwrap_or_else(|| "NULL::text".to_string());
    if matches!(column.binding, Binding::Row(_)) {
        // Its project's key sealed it.
        values.push(PROJECT_KEY_PREFIX.into());
        condition = format!(
            "({condition}) AND NOT starts_with({name}, ${})",
            values.len()
        );
    }
    Some(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            "SELECT {name}::text AS stored, ({associated})::text AS associated FROM {} \
             WHERE {condition}",
            quoted(column.table)
        ),
        values,
    ))
}

/// A value without its marker.
struct Secret {
    text: String,
    form: Form,
    origin: Origin,
}

fn secrets_in(column: &EncryptedColumn, stored: &str) -> Vec<Secret> {
    let secret = |text: &str, form, path: &[&str]| Secret {
        text: text.to_string(),
        form,
        origin: origin(column, path),
    };
    match column.placement {
        Placement::Whole(form) => form
            .sealed_part(stored)
            .map(|text| secret(text, form, &[]))
            .into_iter()
            .collect(),
        Placement::WhenTrue(_) => vec![secret(stored, Form::Sealed, &[])],
        Placement::Json(fields) => {
            let Ok(document) = serde_json::from_str(stored) else {
                return Vec::new();
            };
            fields
                .iter()
                .flat_map(|field: &JsonField| {
                    field
                        .sealed(&document)
                        .into_iter()
                        .map(|text| secret(text, field.form, field.path))
                })
                .collect()
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
