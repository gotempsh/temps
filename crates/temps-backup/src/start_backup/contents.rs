// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What is in the tables, as counts and digests, from the database and from the
//! text `pg_restore` makes of a dump. The two are equal when nothing is missing
//! and no sealed value differs.
//!
//! Neither side holds a table in memory: a digest is a sum over the rows, so their
//! order does not matter, and a line of the dump is one row.

use std::collections::BTreeMap;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};
use sha2::{Digest, Sha256};
use temps_core::stored_encryption::columns;

/// Digests fetched at a time.
const PAGE: usize = 2000;

/// The values of one column: how many, and the sum of their SHA-256 digests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Values {
    count: u64,
    sum: [u64; 4],
}

impl Values {
    fn add(&mut self, digest: &[u8]) {
        self.count += 1;
        for (word, bytes) in self.sum.iter_mut().zip(digest.as_chunks::<8>().0) {
            *word = word.wrapping_add(u64::from_be_bytes(*bytes));
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Table {
    rows: u64,
    /// By column, the ones that hold sealed values.
    values: BTreeMap<String, Values>,
}

/// What a dump holds, by `schema.table`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Contents(BTreeMap<String, Table>);

impl Contents {
    #[cfg(test)]
    pub(super) fn has(&self, table: &str) -> bool {
        self.0.contains_key(table)
    }
}

/// What it has to hold.
#[derive(Debug, Default)]
pub(super) struct Expected(Contents);

impl Expected {
    pub(super) fn tables(&self) -> u64 {
        self.0 .0.len() as u64
    }

    pub(super) fn rows(&self) -> u64 {
        self.0 .0.values().map(|table| table.rows).sum()
    }

    pub(super) fn sealed_values(&self) -> u64 {
        let values = self.0 .0.values().flat_map(|table| table.values.values());
        values.map(|values| values.count).sum()
    }

    /// The first difference, if there is one.
    pub(super) fn compare(&self, found: &Contents) -> Result<(), String> {
        let empty = Table::default();
        for (name, expected) in &self.0 .0 {
            let found = found.0.get(name).unwrap_or(&empty);
            if found.rows != expected.rows {
                return Err(format!(
                    "{name} has {} rows and the backup has {}",
                    expected.rows, found.rows
                ));
            }
            for (column, values) in &expected.values {
                let found = found.values.get(column).cloned().unwrap_or_default();
                if &found != values {
                    return Err(format!(
                        "{} values of {name}.{column} are not in the backup as they are stored",
                        values.count
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The tables with registered columns.
pub(super) fn tables_with_values() -> Vec<String> {
    let mut tables: Vec<String> = columns()
        .iter()
        .map(|column| column.table.to_string())
        .collect();
    tables.dedup();
    tables
}

fn columns_of(table: &str) -> impl Iterator<Item = &'static str> + '_ {
    columns()
        .into_iter()
        .filter(move |column| column.table == table)
        .map(|column| column.column)
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Count the rows of every table but `left_out`, and digest what is in the
/// registered columns, in the snapshot of `transaction`. The parts of a table that
/// is split into several are tables of their own, in the dump as well.
pub(super) async fn of_database(
    transaction: &DatabaseTransaction,
    left_out: &[String],
) -> Result<Expected, DbErr> {
    let tables = transaction
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "WITH RECURSIVE kept AS ( \
                 SELECT c.oid FROM pg_class c \
                 WHERE c.relkind IN ('r', 'p') AND c.relnamespace = 'public'::regnamespace \
                   AND NOT c.relname = ANY(string_to_array($1, ',')) \
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass \
                                   AND d.objid = c.oid AND d.deptype = 'e') \
                 UNION SELECT i.inhrelid FROM pg_inherits i JOIN kept ON kept.oid = i.inhparent) \
             SELECT n.nspname::text AS schema, c.relname::text AS name \
             FROM kept JOIN pg_class c ON c.oid = kept.oid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind = 'r' ORDER BY 1, 2",
            [left_out.join(",").into()],
        ))
        .await?;
    let mut contents = Contents::default();
    for row in tables {
        let schema: String = row.try_get("", "schema")?;
        let name: String = row.try_get("", "name")?;
        let from = format!("{}.{}", quoted(&schema), quoted(&name));
        let rows: i64 = transaction
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT count(*) AS rows FROM ONLY {from}"),
            ))
            .await?
            .map_or(Ok(0), |row| row.try_get("", "rows"))?;
        let mut table = Table {
            rows: u64::try_from(rows).unwrap_or(0),
            values: BTreeMap::new(),
        };
        if schema == "public" && rows > 0 {
            for column in columns_of(&name) {
                if let Some(values) = digests(transaction, &from, &name, column).await? {
                    table.values.insert(column.to_string(), values);
                }
            }
        }
        contents.0.insert(format!("{schema}.{name}"), table);
    }
    Ok(Expected(contents))
}

/// `None` when this database does not have the column.
async fn digests(
    transaction: &DatabaseTransaction,
    from: &str,
    table: &str,
    column: &str,
) -> Result<Option<Values>, DbErr> {
    let exists = transaction
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT 1 AS found FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
            [table.into(), column.into()],
        ))
        .await?;
    if exists.is_none() {
        return Ok(None);
    }
    let column = quoted(column);
    transaction
        .execute_unprepared(&format!(
            "DECLARE stored_digests NO SCROLL CURSOR FOR \
             SELECT sha256(convert_to({column}::text, 'UTF8')) AS digest \
             FROM ONLY {from} WHERE {column} IS NOT NULL"
        ))
        .await?;
    let mut values = Values::default();
    loop {
        let rows = transaction
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("FETCH {PAGE} FROM stored_digests"),
            ))
            .await?;
        for row in &rows {
            values.add(&row.try_get::<Vec<u8>>("", "digest")?);
        }
        if rows.len() < PAGE {
            break;
        }
    }
    transaction
        .execute_unprepared("CLOSE stored_digests")
        .await?;
    Ok(Some(values))
}

/// Reads the text of a dump as it comes.
#[derive(Debug, Default)]
pub(super) struct Reader {
    contents: Contents,
    /// The rest of the last piece, without its end of line.
    line: Vec<u8>,
    copying: Option<Copying>,
}

#[derive(Debug)]
struct Copying {
    name: String,
    /// Where in a row the registered columns are.
    columns: Vec<(usize, &'static str)>,
    table: Table,
}

impl Reader {
    pub(super) fn feed(&mut self, mut bytes: &[u8]) {
        while let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            if self.line.is_empty() {
                self.read(&bytes[..end]);
            } else {
                let mut line = std::mem::take(&mut self.line);
                line.extend_from_slice(&bytes[..end]);
                self.read(&line);
                line.clear();
                // Its room is used again.
                self.line = line;
            }
            bytes = &bytes[end + 1..];
        }
        self.line.extend_from_slice(bytes);
    }

    /// What was read, unless it ended in the middle of a table.
    pub(super) fn finish(self) -> Result<Contents, String> {
        match self.copying {
            Some(copying) => Err(format!("it ends in the middle of {}", copying.name)),
            None => Ok(self.contents),
        }
    }

    fn read(&mut self, line: &[u8]) {
        let Some(copying) = &mut self.copying else {
            self.copying = std::str::from_utf8(line).ok().and_then(begins_copy);
            return;
        };
        if line == b"\\." {
            if let Some(copying) = self.copying.take() {
                self.contents.0.insert(copying.name, copying.table);
            }
            return;
        }
        copying.table.rows += 1;
        if copying.columns.is_empty() {
            return;
        }
        for (index, field) in line.split(|byte| *byte == b'\t').enumerate() {
            let Some((_, column)) = copying.columns.iter().find(|(at, _)| *at == index) else {
                continue;
            };
            if field != b"\\N" {
                let values = copying.table.values.entry((*column).to_string());
                values
                    .or_default()
                    .add(&Sha256::digest(unescaped(field).as_ref()));
            }
        }
    }
}

/// `COPY public.secrets (id, value) FROM stdin;`
fn begins_copy(line: &str) -> Option<Copying> {
    let inside = line.strip_prefix("COPY ")?.strip_suffix(") FROM stdin;")?;
    let (name, columns) = inside.split_once(" (")?;
    let (schema, table) = name.split_once('.')?;
    let plain = |name: &str| name.trim_matches('"').replace("\"\"", "\"");
    let (schema, table) = (plain(schema), plain(table));
    let registered: Vec<&'static str> = match schema.as_str() {
        "public" => columns_of(&table).collect(),
        _ => Vec::new(),
    };
    Some(Copying {
        name: format!("{schema}.{table}"),
        columns: columns
            .split(", ")
            .enumerate()
            .filter_map(|(index, name)| {
                let name = plain(name);
                let column = registered.iter().find(|column| **column == name)?;
                Some((index, *column))
            })
            .collect(),
        table: Table::default(),
    })
}

/// A field without the escapes `COPY` writes.
fn unescaped(field: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !field.contains(&b'\\') {
        return field.into();
    }
    let mut plain = Vec::with_capacity(field.len());
    let mut bytes = field.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            plain.push(byte);
            continue;
        }
        plain.push(match bytes.next() {
            Some(b'b') => 8,
            Some(b'f') => 12,
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'v') => 11,
            Some(other) => other,
            None => b'\\',
        });
    }
    plain.into()
}

#[cfg(test)]
mod tests;
