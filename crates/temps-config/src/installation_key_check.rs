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
//! ([`crate::installation_key_doubt`]). Where that start already opened some, the
//! other key has to have opened more than half of all there were: an unclear
//! result stays one, whichever key comes next and whatever is saved meanwhile.

use std::sync::LazyLock;

use futures::TryStreamExt;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, StreamTrait, Value,
};
use serde::{Deserialize, Serialize};
use temps_core::stored_encryption::{
    EncryptedColumn, Form, JsonField, Placement, ANY_KEY, ENCRYPTED_COLUMNS,
};
use temps_core::EncryptionService;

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
    /// A workflow's: its project's key, or a payload sealed without one.
    Workflow,
    /// An earlier release wrote it, and nothing reads, replaces or removes it
    /// any more. So it still is what the first key sealed.
    Unused,
    /// Temps made it for something that is over soon, such as a deployment.
    MadeForOnce,
    /// Replaced every day, so after a day with the wrong key it opens with it.
    ReplacedDaily,
}

const ORIGINS: [Origin; 7] = [
    Origin::Entered,
    Origin::EnteredAndSealedLater,
    Origin::Made,
    Origin::Workflow,
    Origin::Unused,
    Origin::MadeForOnce,
    Origin::ReplacedDaily,
];

/// What a lost key takes away from people. As long as one of these does not
/// open, a key that once did not fit is not the right one.
const ENTERED: [Origin; 2] = [Origin::Entered, Origin::EnteredAndSealedLater];

/// What lasts although nobody entered it. Temps makes the first with any key, so
/// it says nothing for a key that opens none of the others.
const LASTING: [Origin; 3] = [Origin::Made, Origin::Workflow, Origin::Unused];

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
    ("workflow_events", "payload_encrypted", Origin::Workflow),
    ("workflow_project_keys", "wrapped_key", Origin::Workflow),
    ("workflow_runs", "error_encrypted", Origin::Workflow),
    ("workflow_runs", "input_encrypted", Origin::Workflow),
    ("workflow_runs", "output_encrypted", Origin::Workflow),
    ("workflow_steps", "error_encrypted", Origin::Workflow),
    ("workflow_steps", "result_encrypted", Origin::Workflow),
    (
        "workspace_sessions",
        "preview_password_encrypted",
        Origin::Unused,
    ),
];

/// What a run's payload is sealed with besides the key.
macro_rules! of_run {
    ($field:literal) => {
        concat!(
            "'temps-workflows/v1|project:' || workflow_runs.project_id || '|environment:' || \
             workflow_runs.environment_id || '|run:' || workflow_runs.id || '|",
            $field,
            "'"
        )
    };
}

/// What a step's payload is sealed with besides the key.
macro_rules! of_step {
    ($field:literal) => {
        concat!(
            "(SELECT 'temps-workflows/v1|project:' || r.project_id || '|environment:' || \
             r.environment_id || '|run:' || r.id FROM workflow_runs r \
             WHERE r.id = workflow_steps.run_id) || '|step-' || workflow_steps.sequence || '-",
            $field,
            "'"
        )
    };
}

/// The associated data of the columns with a [`Binding::Row`], as SQL over the
/// row. `temps-workflows` seals them, and has a test that compares the two.
const ASSOCIATED_DATA: &[(&str, &str, &str)] = &[
    (
        "workflow_events",
        "payload_encrypted",
        "'temps-workflows/v1|project:' || workflow_events.project_id || '|environment:' || \
         workflow_events.environment_id || '|run:00000000-0000-0000-0000-000000000000|event|' || \
         octet_length(workflow_events.name) || ':' || workflow_events.name || '|' || \
         octet_length(workflow_events.event_key) || ':' || workflow_events.event_key",
    ),
    (
        "workflow_project_keys",
        "wrapped_key",
        "'temps/project-data-key/v1/' || workflow_project_keys.project_id || '/' || \
         workflow_project_keys.id",
    ),
    ("workflow_runs", "error_encrypted", of_run!("error")),
    ("workflow_runs", "input_encrypted", of_run!("input")),
    ("workflow_runs", "output_encrypted", of_run!("output")),
    ("workflow_steps", "error_encrypted", of_step!("error")),
    ("workflow_steps", "result_encrypted", of_step!("result")),
];

/// Messages of a development session, gone within minutes. They say nothing.
const NOT_TRIED: &[(&str, &str)] = &[
    ("workflow_dev_requests", "request_encrypted"),
    ("workflow_dev_requests", "response_encrypted"),
];

/// Sealed with a project's own key, and not with this one.
const PROJECT_KEY_MARKER: &str = "pk1:";

fn associated_data(column: &EncryptedColumn) -> Option<&'static str> {
    ASSOCIATED_DATA
        .iter()
        .find(|(table, name, _)| column.table == *table && column.column == *name)
        .map(|(_, _, sql)| *sql)
}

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
    /// All there are is outside the database, so it was not tried.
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
    /// It opens only what Temps can have made with it.
    says_nothing_for_it: bool,
    /// Some values are of a column where not all were remembered.
    is_a_part: bool,
}

impl Tally {
    /// A single leftover of an earlier key must not count against a server
    /// that opens the rest, nor a single value it made itself count for it.
    fn opens_most(&self) -> bool {
        self.opened * 2 > self.tried && !self.says_nothing_for_it
    }

    fn evidence(&self) -> KeyEvidence {
        if self.opens_most() {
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
        self.is_a_part |= other.is_a_part;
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
    if let Some(doubt) = doubt {
        let all = decisive(db, encryption, None).await?;
        // A key that did not fit can have sealed most of what there is now.
        let before = decisive(db, encryption, Some(&doubt.values)).await?;
        let remembers = before.is_some();
        if let Some(evidence) = after_another_key(db, encryption, doubt, all, before).await? {
            if remembers {
                return Ok(Judgement {
                    evidence,
                    remember: None,
                    remembered: Vec::new(),
                });
            }
            return judgement(db, encryption, evidence).await;
        }
    }
    let evidence = match decisive(db, encryption, None).await? {
        Some(found) => found.evidence(),
        None if is_only_in_blob_storage(db).await? => KeyEvidence::CannotTell,
        None => KeyEvidence::NothingStored,
    };
    judgement(db, encryption, evidence).await
}

/// What a key is after another did not fit. `all` is what decides of the values
/// there are now, `before` of those that are remembered. `None` when there is
/// neither.
async fn after_another_key(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    doubt: &crate::installation_key_doubt::Before,
    all: Option<Tally>,
    before: Option<Tally>,
) -> Result<Option<KeyEvidence>, DbErr> {
    let is_most = |found: &Option<Tally>| found.as_ref().is_some_and(Tally::opens_most);
    let first_opened_none = doubt.opened == 0;
    // This key sealed nothing since the first one started, so all it opens is
    // from before.
    let most_of_then = all
        .as_ref()
        .is_some_and(|found| found.opened * 2 > doubt.tried && !found.says_nothing_for_it);
    // What the first did not open is remembered, unless it was too much. A part
    // of it says nothing about the rest, which can be of a third key.
    let before = before.filter(|found| !found.is_a_part);
    let unopened = doubt.tried.saturating_sub(doubt.opened);
    let fits = most_of_then
        || if first_opened_none {
            is_most(&all) || is_most(&before)
        } else {
            before
                .as_ref()
                .is_some_and(|found| found.opened * unopened * 2 > found.tried * doubt.tried)
        };
    if fits {
        return Ok(Some(KeyEvidence::Opens));
    }
    let Some(found) = all.or(before) else {
        return Ok(None);
    };
    if first_opened_none {
        return Ok(Some(found.doubtful()));
    }
    // It was unclear, until somebody entered the others again or deleted them.
    let mut entered = Tally::default();
    for wanted in ENTERED {
        entered.add(tally(db, encryption, wanted, None).await?);
    }
    let left = if entered.tried > 0 { entered } else { found };
    Ok(Some(if left.opened == left.tried {
        KeyEvidence::Opens
    } else {
        left.doubtful()
    }))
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
        if ENTERED.contains(&wanted) {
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

/// Whether there are payloads in blob storage that no project's key sealed. No
/// server looks there before it knows its key.
async fn is_only_in_blob_storage(db: &DatabaseConnection) -> Result<bool, DbErr> {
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
    let mut found = db.stream(rows_with_secrets(column, None, &[])).await?;
    while let Some(row) = found.try_next().await? {
        let associated: Option<String> = row.try_get("", "associated")?;
        for (secret, form) in secrets_in(column, wanted, &row.try_get::<String>("", "stored")?) {
            // One that may be plain must not be copied.
            if form == Form::SealedOrPlain || opens(encryption, &secret, associated.as_deref()) {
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

/// The columns with values of that origin.
fn tried_columns(wanted: Origin) -> impl Iterator<Item = &'static EncryptedColumn> {
    ENCRYPTED_COLUMNS
        .iter()
        .filter(|column| !NOT_TRIED.contains(&(column.table, column.column)))
        .filter(move |column| has_origin(column, wanted))
}

/// The values that decide, or `None` when there are none to go by. With `only`,
/// no other value counts.
async fn decisive(
    db: &DatabaseConnection,
    encryption: &EncryptionService,
    only: Option<&[RememberedValues]>,
) -> Result<Option<Tally>, DbErr> {
    let mut lasting = Tally::default();
    for wanted in ORIGINS {
        let found = tally(db, encryption, wanted, only).await?;
        if LASTING.contains(&wanted) {
            lasting.says_nothing_for_it |=
                wanted != Origin::Made && found.tried > 0 && found.opened == 0;
            lasting.add(found);
            if wanted == LASTING[LASTING.len() - 1] && lasting.tried > 0 {
                return Ok(Some(lasting));
            }
        } else if found.tried > 0 {
            return Ok(Some(found));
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
        let tried = tally.tried;
        try_column(db, encryption, column, wanted, starts, &mut tally).await?;
        tally.is_a_part |= starts.len() >= REMEMBERED_PER_COLUMN && tally.tried > tried;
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
    // Streamed: there can be more of them than fit in memory.
    let mut found = db.stream(rows_with_secrets(column, None, starts)).await?;
    while let Some(row) = found.try_next().await? {
        let associated: Option<String> = row.try_get("", "associated")?;
        for (secret, form) in secrets_in(column, wanted, &row.try_get::<String>("", "stored")?) {
            if !starts.is_empty() && !starts.iter().any(|start| secret.starts_with(start)) {
                continue;
            }
            let opens = opens(encryption, &secret, associated.as_deref());
            // One that may be plain says nothing when it does not open.
            if !opens && form == Form::SealedOrPlain {
                continue;
            }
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
fn opens(encryption: &EncryptionService, secret: &str, associated: Option<&str>) -> bool {
    let opened = match associated {
        Some(data) => encryption.decrypt_with_aad(secret, data.as_bytes()),
        None => encryption.decrypt(secret),
    };
    opened.is_ok_and(|opened| {
        !MARKERS
            .iter()
            .any(|marker| opened.starts_with(marker.as_bytes()))
    })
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
    for column in ENCRYPTED_COLUMNS {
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
fn rows_with_secrets(column: &EncryptedColumn, limit: Option<u64>, starts: &[String]) -> Statement {
    let name = quoted(column.column);
    let mut values: Vec<Value> = Vec::new();
    let whole = |form: Form, values: &mut Vec<Value>| match form {
        Form::Marked(marker) => {
            values.push(marker.into());
            format!("starts_with({name}, ${})", values.len())
        }
        Form::Sealed | Form::SealedOrPlain => format!("{name} <> ''"),
    };
    let mut condition = match column.placement {
        Placement::Whole(form) => whole(form, &mut values),
        Placement::WhenTrue(flag) => {
            format!("{} AND {}", quoted(flag), whole(Form::Sealed, &mut values))
        }
        Placement::Json(fields) => fields
            .iter()
            .filter_map(|field| match field.form {
                Form::Marked(marker) => Some(marker.to_string()),
                Form::Sealed | Form::SealedOrPlain => field
                    .path
                    .iter()
                    .rev()
                    .find(|key| **key != ANY_KEY)
                    .map(|key| format!("\"{key}\"")),
            })
            .map(|text| {
                values.push(text.into());
                format!("position(${} in {name}::text) > 0", values.len())
            })
            .collect::<Vec<_>>()
            .join(" OR "),
    };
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
    let associated = associated_data(column);
    if associated.is_some() {
        values.push(PROJECT_KEY_MARKER.into());
        condition = format!(
            "({condition}) AND NOT starts_with({name}, ${})",
            values.len()
        );
    }
    let associated = associated.unwrap_or("NULL::text");
    let limit = limit.map_or_else(String::new, |rows| format!(" LIMIT {rows}"));
    Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        format!(
            "SELECT {name}::text AS stored, {associated} AS associated FROM {} WHERE {condition}{limit}",
            quoted(column.table)
        ),
        values,
    )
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

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

#[cfg(test)]
mod tests;
