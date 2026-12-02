// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Batch `INSERT`s whose SQL text does not depend on the batch size.
//!
//! A multi-row `INSERT ... VALUES ($1, ..), ($40, ..)` is different SQL for
//! every row count, and sqlx prepares and caches each distinct text per pooled
//! connection (up to 100 statements each). A background writer flushing
//! batches of 1 to 1,000 rows therefore fills every connection's cache with
//! statements carrying tens of thousands of parameter types and SQL strings of
//! hundreds of kilobytes, plus I/O buffers grown to fit them, and that memory
//! stays for as long as the connection lives: in a load test the proxy log
//! writer alone pinned about 250 MB this way.
//!
//! [`JsonRowsInsert`] sends the rows as ONE `jsonb` array instead, expanded in
//! the database by `jsonb_populate_record`, which takes every column's type
//! from the table's own row type. The statement text is fixed, so each
//! connection prepares and caches it once, and `NULL` values need no special
//! handling. Rows are inserted in array order (`WITH ORDINALITY ... ORDER BY`),
//! which callers that sort rows into a lock order rely on.

use sea_orm::{DatabaseBackend, Statement, Value};
use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

/// A fixed-shape `INSERT` of rows passed as a `jsonb` array of objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRowsInsert {
    table: String,
    sql: String,
    shared_columns: usize,
    row_columns: Vec<String>,
}

/// Why a [`JsonRowsInsert`] could not be built.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum JsonRowsInsertError {
    #[error(
        "invalid SQL identifier {identifier:?} for a JSON rows insert into {table:?}: \
         only lowercase letters, digits and underscores are allowed"
    )]
    InvalidIdentifier { table: String, identifier: String },
    #[error("a JSON rows insert into {table:?} needs at least one per-row column")]
    NoRowColumns { table: String },
    #[error("could not encode {rows} rows for {table:?} as JSON: {reason}")]
    Encode {
        table: String,
        rows: usize,
        reason: String,
    },
}

fn check_identifier(table: &str, identifier: &str) -> Result<(), JsonRowsInsertError> {
    let valid = !identifier.is_empty()
        && !identifier.starts_with(|c: char| c.is_ascii_digit())
        && identifier
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(JsonRowsInsertError::InvalidIdentifier {
            table: table.to_string(),
            identifier: identifier.to_string(),
        })
    }
}

impl JsonRowsInsert {
    /// An insert into `table` where `shared_columns` take one value for the
    /// whole batch (bound as `$1..`) and `row_columns` are read from each
    /// row object by name. A key missing from a row object inserts `NULL`.
    pub fn new(
        table: &str,
        shared_columns: &[&str],
        row_columns: &[&str],
    ) -> Result<Self, JsonRowsInsertError> {
        check_identifier(table, table)?;
        if row_columns.is_empty() {
            return Err(JsonRowsInsertError::NoRowColumns {
                table: table.to_string(),
            });
        }
        for column in shared_columns.iter().chain(row_columns) {
            check_identifier(table, column)?;
        }
        let quoted = |column: &&str| format!("\"{column}\"");
        let insert_columns: Vec<String> = shared_columns
            .iter()
            .chain(row_columns)
            .map(quoted)
            .collect();
        let selected: Vec<String> = (1..=shared_columns.len())
            .map(|index| format!("${index}"))
            .chain(row_columns.iter().map(|column| format!("r.\"{column}\"")))
            .collect();
        let rows_param = shared_columns.len() + 1;
        let sql = format!(
            "INSERT INTO \"{table}\" ({columns}) SELECT {selected} \
             FROM jsonb_array_elements(${rows_param}::jsonb) WITH ORDINALITY AS e(doc, ord) \
             CROSS JOIN LATERAL jsonb_populate_record(NULL::\"{table}\", e.doc) AS r \
             ORDER BY e.ord",
            columns = insert_columns.join(", "),
            selected = selected.join(", "),
        );
        Ok(Self {
            table: table.to_string(),
            sql,
            shared_columns: shared_columns.len(),
            row_columns: row_columns
                .iter()
                .map(|column| column.to_string())
                .collect(),
        })
    }

    /// Append a fixed clause, such as `ON CONFLICT (a, b) DO NOTHING`. It is
    /// SQL written in the calling code, never data.
    pub fn with_suffix(mut self, suffix: &'static str) -> Self {
        self.sql.push(' ');
        self.sql.push_str(suffix);
        self
    }

    /// The SQL text, identical for every batch.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// The statement inserting `rows`, each serialized as one JSON object
    /// keyed by column name, with `shared` bound to the shared columns in
    /// order. The rows are encoded straight to JSON text and cast to `jsonb`
    /// by the statement, without an intermediate `serde_json::Value` tree.
    ///
    /// # Panics
    ///
    /// In debug builds, when `shared` does not match the shared columns.
    pub fn statement<T: Serialize>(
        &self,
        shared: Vec<Value>,
        rows: &[T],
    ) -> Result<Statement, JsonRowsInsertError> {
        self.statement_with_payload(shared, rows, rows.len())
    }

    /// Like [`Self::statement`], for callers that already build one
    /// `Vec<Value>` per row: `rows[i][j]` is row `i`'s value for the `j`-th
    /// per-row column given to [`Self::new`]. Each value is written straight
    /// into the one JSON payload, as [`value_to_json`] would convert it,
    /// without building a second set of row objects.
    pub fn statement_from_values(
        &self,
        shared: Vec<Value>,
        rows: &[Vec<Value>],
    ) -> Result<Statement, JsonRowsInsertError> {
        if let Some((index, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.len() != self.row_columns.len())
        {
            return Err(JsonRowsInsertError::Encode {
                table: self.table.clone(),
                rows: rows.len(),
                reason: format!(
                    "row {index} has {} values for the {} columns {:?}",
                    row.len(),
                    self.row_columns.len(),
                    self.row_columns
                ),
            });
        }
        let payload = PositionalRows {
            columns: &self.row_columns,
            rows,
        };
        self.statement_with_payload(shared, &payload, rows.len())
    }

    /// The statement binding `shared` and then `payload`, which serializes
    /// to the JSON array of `rows` row objects.
    fn statement_with_payload<P: Serialize + ?Sized>(
        &self,
        shared: Vec<Value>,
        payload: &P,
        rows: usize,
    ) -> Result<Statement, JsonRowsInsertError> {
        debug_assert_eq!(
            shared.len(),
            self.shared_columns,
            "one value per shared column"
        );
        let json = serde_json::to_string(payload).map_err(|error| JsonRowsInsertError::Encode {
            table: self.table.clone(),
            rows,
            reason: error.to_string(),
        })?;
        let mut values = shared;
        values.push(Value::String(Some(Box::new(json))));
        Ok(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            &self.sql,
            values,
        ))
    }
}

/// Rows of positional values, serialized as the JSON array of objects keyed
/// by column name, one row at a time into the output buffer.
struct PositionalRows<'a> {
    columns: &'a [String],
    rows: &'a [Vec<Value>],
}

impl Serialize for PositionalRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.rows.len()))?;
        for (index, row) in self.rows.iter().enumerate() {
            seq.serialize_element(&PositionalRow {
                index,
                columns: self.columns,
                values: row,
            })?;
        }
        seq.end()
    }
}

struct PositionalRow<'a> {
    index: usize,
    columns: &'a [String],
    values: &'a [Value],
}

impl Serialize for PositionalRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.columns.len()))?;
        for (column, value) in self.columns.iter().zip(self.values) {
            map.serialize_key(column)?;
            map.serialize_value(&ColumnValue {
                index: self.index,
                column,
                value,
            })?;
        }
        map.end()
    }
}

/// One row's value for one column; an encoding error names both.
struct ColumnValue<'a> {
    index: usize,
    column: &'a str,
    value: &'a Value,
}

impl Serialize for ColumnValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match unsupported(self.value) {
            Some(reason) => Err(S::Error::custom(format!(
                "row {}, {}: {reason}",
                self.index, self.column
            ))),
            None => BoundValue(self.value).serialize(serializer),
        }
    }
}

/// Why `value` cannot be written as JSON that reads back as itself, if so.
fn unsupported(value: &Value) -> Option<String> {
    match value {
        // `jsonb_populate_record` reads a JSON `null` field as SQL `NULL`, so
        // a JSON `null` value cannot be stored as itself this way: refuse it
        // rather than silently storing something else.
        Value::Json(Some(json)) if json.is_null() => Some(
            "a JSON null value would be stored as SQL NULL; bind None for NULL instead".to_string(),
        ),
        Value::Array(_, Some(items)) => items.iter().find_map(unsupported),
        Value::Bool(_)
        | Value::TinyInt(_)
        | Value::SmallInt(_)
        | Value::Int(_)
        | Value::BigInt(_)
        | Value::TinyUnsigned(_)
        | Value::SmallUnsigned(_)
        | Value::Unsigned(_)
        | Value::BigUnsigned(_)
        | Value::Float(_)
        | Value::Double(_)
        | Value::String(_)
        | Value::Char(_)
        | Value::Json(_)
        | Value::ChronoDateTimeUtc(_)
        | Value::ChronoDateTimeWithTimeZone(_)
        | Value::ChronoDate(_)
        | Value::Uuid(_)
        | Value::Array(_, None) => None,
        other => Some(format!("unsupported value kind {other:?}")),
    }
}

/// A value [`unsupported`] accepts, written as the JSON
/// `jsonb_populate_record` reads back into the same column type.
struct BoundValue<'a>(&'a Value);

impl Serialize for BoundValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn or_null<S: Serializer, T>(
            serializer: S,
            value: &Option<T>,
            write: impl FnOnce(S, &T) -> Result<S::Ok, S::Error>,
        ) -> Result<S::Ok, S::Error> {
            match value {
                Some(value) => write(serializer, value),
                None => serializer.serialize_none(),
            }
        }
        fn float<S: Serializer>(serializer: S, value: f64) -> Result<S::Ok, S::Error> {
            match float_spelling(value) {
                Some(spelling) => serializer.serialize_str(spelling),
                None => serializer.serialize_f64(value),
            }
        }
        match self.0 {
            Value::Bool(v) => or_null(serializer, v, |s, v| s.serialize_bool(*v)),
            Value::TinyInt(v) => or_null(serializer, v, |s, v| s.serialize_i8(*v)),
            Value::SmallInt(v) => or_null(serializer, v, |s, v| s.serialize_i16(*v)),
            Value::Int(v) => or_null(serializer, v, |s, v| s.serialize_i32(*v)),
            Value::BigInt(v) => or_null(serializer, v, |s, v| s.serialize_i64(*v)),
            Value::TinyUnsigned(v) => or_null(serializer, v, |s, v| s.serialize_u8(*v)),
            Value::SmallUnsigned(v) => or_null(serializer, v, |s, v| s.serialize_u16(*v)),
            Value::Unsigned(v) => or_null(serializer, v, |s, v| s.serialize_u32(*v)),
            Value::BigUnsigned(v) => or_null(serializer, v, |s, v| s.serialize_u64(*v)),
            Value::Float(v) => or_null(serializer, v, |s, v| float(s, f64::from(*v))),
            Value::Double(v) => or_null(serializer, v, |s, v| float(s, *v)),
            Value::String(v) => or_null(serializer, v, |s, v| s.serialize_str(v)),
            Value::Char(v) => or_null(serializer, v, |s, v| s.serialize_char(*v)),
            Value::Json(v) => or_null(serializer, v, |s, v| v.serialize(s)),
            Value::ChronoDateTimeUtc(v) => {
                or_null(serializer, v, |s, v| s.serialize_str(&json_timestamp(v)))
            }
            Value::ChronoDateTimeWithTimeZone(v) => or_null(serializer, v, |s, v| {
                s.serialize_str(&json_timestamp(&v.with_timezone(&chrono::Utc)))
            }),
            Value::ChronoDate(v) => or_null(serializer, v, |s, v| s.serialize_str(&json_date(v))),
            Value::Uuid(v) => or_null(serializer, v, |s, v| s.collect_str(v)),
            Value::Array(_, items) => or_null(serializer, items, |s, items| {
                let mut seq = s.serialize_seq(Some(items.len()))?;
                for item in items.iter() {
                    seq.serialize_element(&BoundValue(item))?;
                }
                seq.end()
            }),
            other => Err(S::Error::custom(format!(
                "unsupported value kind {other:?}"
            ))),
        }
    }
}

/// A bound value as the JSON `jsonb_populate_record` reads back into the
/// same column type: numbers and booleans as JSON, timestamps at the
/// microsecond a bound parameter stores, floats through [`json_float`],
/// `NULL`s as `null`. Kinds no writer here binds (raw bytes, decimals, ...)
/// and a JSON `null` value (which would be stored as SQL `NULL`) are refused
/// rather than guessed at.
pub fn value_to_json(value: &Value) -> Result<serde_json::Value, String> {
    if let Some(reason) = unsupported(value) {
        return Err(reason);
    }
    serde_json::to_value(BoundValue(value)).map_err(|error| error.to_string())
}

/// A float as a JSON value PostgreSQL reads back exactly: a number when it
/// is finite and not negative zero, otherwise its `'NaN'` / `'Infinity'` /
/// `'-Infinity'` / `'-0'` spelling. JSON has no such numbers (`serde_json`
/// would write `null`), and a JSON `-0` loses its sign in `jsonb`.
pub fn json_float(value: f64) -> serde_json::Value {
    match float_spelling(value) {
        Some(spelling) => serde_json::Value::from(spelling),
        None => serde_json::Value::from(value),
    }
}

/// The text spelling of a float a JSON number cannot carry.
fn float_spelling(value: f64) -> Option<&'static str> {
    if value.is_nan() {
        Some("NaN")
    } else if value == f64::INFINITY {
        Some("Infinity")
    } else if value == f64::NEG_INFINITY {
        Some("-Infinity")
    } else if value == 0.0 && value.is_sign_negative() {
        Some("-0")
    } else {
        None
    }
}

/// A timestamp as JSON text with exactly the microsecond a bound parameter
/// stores, so a value that is part of a key compares equal whichever way it
/// was written. sqlx binds the whole microseconds since PostgreSQL's epoch
/// (2000-01-01), truncated toward zero: a sub-microsecond remainder rounds
/// down after the epoch and up before it.
pub fn json_timestamp(value: &chrono::DateTime<chrono::Utc>) -> String {
    use chrono::Timelike;
    let bound = postgres_epoch()
        .and_then(|epoch| {
            let micros = value.signed_duration_since(epoch).num_microseconds()?;
            epoch.checked_add_signed(chrono::TimeDelta::microseconds(micros))
        })
        .unwrap_or(*value);
    let (date, era) = postgres_date_parts(&bound.date_naive());
    format!(
        "{date}T{:02}:{:02}:{:02}.{:06}Z{era}",
        bound.hour(),
        bound.minute(),
        bound.second(),
        bound.nanosecond() % 1_000_000_000 / 1_000,
    )
}

/// A date in PostgreSQL's input notation: `YYYY-MM-DD`, with years up to
/// 1 BC (chrono's year 0 and earlier) written as the positive year followed
/// by ` BC`, which is the only way PostgreSQL reads them as text.
pub fn json_date(value: &chrono::NaiveDate) -> String {
    let (date, era) = postgres_date_parts(value);
    format!("{date}{era}")
}

/// `YYYY-MM-DD` and the era suffix (`""` or `" BC"`) of `value`.
fn postgres_date_parts(value: &chrono::NaiveDate) -> (String, &'static str) {
    use chrono::Datelike;
    let year = value.year();
    let (year, era) = if year <= 0 {
        (1 - i64::from(year), " BC")
    } else {
        (i64::from(year), "")
    };
    (
        format!("{year:04}-{:02}-{:02}", value.month(), value.day()),
        era,
    )
}

/// [`json_timestamp`] as a `serialize_with` function, for timestamp fields of
/// row structs passed to [`JsonRowsInsert::statement`].
pub fn serialize_timestamp<S: Serializer>(
    value: &chrono::DateTime<chrono::Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&json_timestamp(value))
}

fn postgres_epoch() -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::NaiveDate::from_ymd_opt(2000, 1, 1)?
        .and_hms_opt(0, 0, 0)
        .map(|epoch| epoch.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::ConnectionTrait;

    #[test]
    fn the_sql_is_the_same_whatever_the_batch_size() {
        let insert = JsonRowsInsert::new("events", &["created"], &["name", "size"]).unwrap();
        let small = insert
            .statement(vec![Value::from(1i32)], &[serde_json::json!({"name": "a"})])
            .unwrap();
        let rows: Vec<serde_json::Value> = (0..1_000)
            .map(|i| serde_json::json!({"name": format!("n{i}"), "size": i}))
            .collect();
        let large = insert.statement(vec![Value::from(1i32)], &rows).unwrap();
        assert_eq!(small.sql, large.sql);
        assert_eq!(small.values.as_ref().map(|v| v.0.len()), Some(2));
        assert_eq!(large.values.as_ref().map(|v| v.0.len()), Some(2));
        assert_eq!(
            insert.sql(),
            "INSERT INTO \"events\" (\"created\", \"name\", \"size\") SELECT $1, r.\"name\", \
             r.\"size\" FROM jsonb_array_elements($2::jsonb) WITH ORDINALITY AS e(doc, ord) \
             CROSS JOIN LATERAL jsonb_populate_record(NULL::\"events\", e.doc) AS r \
             ORDER BY e.ord"
        );
    }

    #[test]
    fn identifiers_outside_the_safe_set_are_rejected() {
        for bad in ["Events", "events; drop", "", "1st", "na\"me", "a-b"] {
            let as_table = JsonRowsInsert::new(bad, &[], &["name"]);
            assert!(
                matches!(as_table, Err(JsonRowsInsertError::InvalidIdentifier { .. })),
                "table {bad:?}"
            );
            let as_column = JsonRowsInsert::new("events", &[], &["name", bad]);
            assert_eq!(
                as_column,
                Err(JsonRowsInsertError::InvalidIdentifier {
                    table: "events".to_string(),
                    identifier: bad.to_string(),
                }),
                "column {bad:?}"
            );
        }
        assert_eq!(
            JsonRowsInsert::new("events", &["created"], &[]),
            Err(JsonRowsInsertError::NoRowColumns {
                table: "events".to_string()
            })
        );
    }

    /// Against a real PostgreSQL: typed columns, `NULL`s, nested JSON and the
    /// array order all survive the round trip.
    #[tokio::test]
    async fn rows_land_typed_with_nulls_in_array_order() {
        let test_db = match temps_test_utils::TestDatabase::new().await {
            Ok(db) => db,
            // Only a missing local container runtime skips: with an external
            // database configured, every setup error is a failure.
            Err(error)
                if !temps_test_utils::external_database_configured()
                    && temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping JSON rows insert test, no container runtime: {error}");
                return;
            }
            Err(error) => panic!("test database could not be set up: {error}"),
        };
        let db = test_db.connection_arc().clone();
        db.execute_unprepared(
            "CREATE TABLE json_rows_insert_probe (
                id bigserial PRIMARY KEY,
                at timestamptz NOT NULL,
                name text NOT NULL,
                code smallint,
                big bigint,
                flag boolean,
                doc jsonb,
                ratio real NOT NULL,
                seen timestamptz,
                day date,
                UNIQUE (name)
            )",
        )
        .await
        .expect("create probe table");

        let insert = JsonRowsInsert::new(
            "json_rows_insert_probe",
            &["at"],
            &["name", "code", "big", "flag", "doc", "ratio", "seen", "day"],
        )
        .unwrap()
        .with_suffix("ON CONFLICT (name) DO NOTHING");
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // Half a microsecond before PostgreSQL's epoch: a bound parameter
        // stores 2000-01-01 00:00:00, and so must the JSON path.
        let before_epoch = chrono::DateTime::parse_from_rfc3339("1999-12-31T23:59:59.999999500Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        // 1 BC (chrono's year 0), which PostgreSQL reads only as `... BC`.
        let bc = chrono::NaiveDate::from_ymd_opt(0, 2, 29)
            .unwrap()
            .and_hms_micro_opt(1, 2, 3, 4)
            .unwrap()
            .and_utc();
        let rows = [
            serde_json::json!({"name": "third", "code": 3, "big": 9_007_199_254_740_993_i64, "flag": true, "doc": {"k": [1, 2]}, "ratio": json_float(0.5)}),
            serde_json::json!({"name": "first", "code": null, "flag": null, "ratio": json_float(f64::NAN)}),
            serde_json::json!({"name": "second", "big": -1, "flag": false, "doc": "text", "ratio": json_float(f64::NEG_INFINITY), "seen": json_timestamp(&at)}),
            serde_json::json!({"name": "fourth", "ratio": json_float(-0.0), "seen": json_timestamp(&before_epoch)}),
            serde_json::json!({"name": "fifth", "ratio": 1, "seen": json_timestamp(&bc), "day": json_date(&bc.date_naive())}),
        ];
        db.execute(insert.statement(vec![Value::from(at)], &rows).unwrap())
            .await
            .expect("insert rows");

        let found = db
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT at, name, code, big, flag, doc, ratio::text AS ratio, seen \
                 FROM json_rows_insert_probe ORDER BY id",
            ))
            .await
            .expect("read rows");
        let get = |row: &sea_orm::QueryResult, column: &str| -> Option<String> {
            row.try_get::<Option<serde_json::Value>>("", column)
                .unwrap()
                .map(|v| v.to_string())
        };
        let names: Vec<String> = found
            .iter()
            .map(|row| row.try_get::<String>("", "name").unwrap())
            .collect();
        assert_eq!(
            names,
            ["third", "first", "second", "fourth", "fifth"],
            "array order kept"
        );
        for row in &found {
            assert_eq!(
                row.try_get::<chrono::DateTime<chrono::Utc>>("", "at")
                    .unwrap(),
                at
            );
        }
        assert_eq!(
            found[0].try_get::<Option<i16>>("", "code").unwrap(),
            Some(3)
        );
        assert_eq!(
            found[0].try_get::<Option<i64>>("", "big").unwrap(),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(
            found[0].try_get::<Option<bool>>("", "flag").unwrap(),
            Some(true)
        );
        assert_eq!(get(&found[0], "doc").as_deref(), Some(r#"{"k":[1,2]}"#));
        assert_eq!(found[1].try_get::<Option<i16>>("", "code").unwrap(), None);
        assert_eq!(found[1].try_get::<Option<i64>>("", "big").unwrap(), None);
        assert_eq!(found[1].try_get::<Option<bool>>("", "flag").unwrap(), None);
        assert_eq!(get(&found[1], "doc"), None);
        assert_eq!(
            found[2].try_get::<Option<bool>>("", "flag").unwrap(),
            Some(false)
        );
        assert_eq!(get(&found[2], "doc").as_deref(), Some(r#""text""#));
        let ratios: Vec<String> = found
            .iter()
            .map(|row| row.try_get::<String>("", "ratio").unwrap())
            .collect();
        assert_eq!(ratios, ["0.5", "NaN", "-Infinity", "-0", "1"]);
        let bc_as_bound = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT COUNT(*)::bigint AS n FROM json_rows_insert_probe \
                 WHERE name = 'fifth' AND seen = $1 AND day = $2",
                [Value::from(bc), Value::from(bc.date_naive())],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "n")
            .unwrap();
        assert_eq!(
            bc_as_bound, 1,
            "BC timestamp and date match their bound forms"
        );
        let same_as_bound = db
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT COUNT(*)::bigint AS n FROM json_rows_insert_probe \
                 WHERE name = 'fourth' AND seen = $1",
                [Value::from(before_epoch)],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "n")
            .unwrap();
        assert_eq!(
            same_as_bound, 1,
            "pre-epoch timestamp matches its bound form"
        );
        assert_eq!(
            found[2]
                .try_get::<Option<chrono::DateTime<chrono::Utc>>>("", "seen")
                .unwrap(),
            Some(at)
        );

        // The suffix applies: a second insert of a present name is skipped.
        db.execute(
            insert
                .statement(
                    vec![Value::from(at)],
                    &[serde_json::json!({"name": "first", "ratio": 1})],
                )
                .unwrap(),
        )
        .await
        .expect("conflicting insert is skipped");
        let count = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT COUNT(*)::bigint AS n FROM json_rows_insert_probe",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>("", "n")
            .unwrap();
        assert_eq!(count, 5);
    }

    #[test]
    fn bound_values_convert_to_the_json_postgres_reads_back() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.000007Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let cases: Vec<(Value, serde_json::Value)> = vec![
            (Value::from(7i32), serde_json::json!(7)),
            (Value::from(Some(-3i64)), serde_json::json!(-3)),
            (Value::Int(None), serde_json::Value::Null),
            (Value::from(2.5f64), serde_json::json!(2.5)),
            (Value::from(f64::NAN), serde_json::json!("NaN")),
            (Value::from(true), serde_json::json!(true)),
            (Value::from("x"), serde_json::json!("x")),
            (Value::String(None), serde_json::Value::Null),
            (
                Value::from(serde_json::json!({"a": 1})),
                serde_json::json!({"a": 1}),
            ),
            (
                Value::from(at),
                serde_json::json!("2026-01-02T03:04:05.000007Z"),
            ),
            (Value::from(vec![1i32, 2]), serde_json::json!([1, 2])),
        ];
        for (value, expected) in cases {
            assert_eq!(value_to_json(&value).unwrap(), expected, "{value:?}");
        }
        assert!(value_to_json(&Value::Bytes(Some(Box::new(vec![0xff])))).is_err());
        assert_eq!(value_to_json(&Value::from(-0.0f64)).unwrap(), "-0");
        assert_eq!(
            value_to_json(&Value::Json(None)).unwrap(),
            serde_json::Value::Null
        );
        assert!(
            value_to_json(&Value::from(serde_json::Value::Null)).is_err(),
            "a JSON null value cannot be told apart from SQL NULL"
        );
    }

    #[test]
    fn positional_rows_use_the_builder_columns() {
        let insert = JsonRowsInsert::new("events", &[], &["a", "b"]).unwrap();
        let statement = insert
            .statement_from_values(
                vec![],
                &[
                    vec![Value::from(1i32), Value::from("x")],
                    vec![Value::Int(None), Value::from(-0.0f64)],
                ],
            )
            .unwrap();
        let payload = match statement.values.unwrap().0.pop() {
            Some(Value::String(Some(json))) => *json,
            other => panic!("expected the JSON payload, got {other:?}"),
        };
        assert_eq!(payload, r#"[{"a":1,"b":"x"},{"a":null,"b":"-0"}]"#);

        let short = insert.statement_from_values(vec![], &[vec![Value::from(1i32)]]);
        assert!(
            matches!(&short, Err(JsonRowsInsertError::Encode { reason, .. }) if reason.contains("row 0 has 1 values")),
            "{short:?}"
        );
        let null_json = insert.statement_from_values(
            vec![],
            &[vec![
                Value::from(1i32),
                Value::from(serde_json::Value::Null),
            ]],
        );
        assert!(
            matches!(&null_json, Err(JsonRowsInsertError::Encode { reason, .. }) if reason.contains("row 0, b:")),
            "{null_json:?}"
        );
    }

    #[test]
    fn floats_and_timestamps_keep_what_postgres_stores() {
        assert_eq!(json_float(1.25), serde_json::json!(1.25));
        assert_eq!(json_float(f64::NAN), serde_json::json!("NaN"));
        assert_eq!(json_float(f64::INFINITY), serde_json::json!("Infinity"));
        assert_eq!(
            json_float(f64::NEG_INFINITY),
            serde_json::json!("-Infinity")
        );
        let ts = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456789Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(json_timestamp(&ts), "2026-01-02T03:04:05.123456Z");
        assert_eq!(json_float(-0.0), serde_json::json!("-0"));
        assert_eq!(json_float(0.0), serde_json::json!(0.0));
        // Before PostgreSQL's epoch the remainder truncates toward the epoch,
        // as sqlx does for a bound parameter.
        let before = chrono::DateTime::parse_from_rfc3339("1999-12-31T23:59:59.999999500Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(json_timestamp(&before), "2000-01-01T00:00:00.000000Z");
        let aligned = chrono::DateTime::parse_from_rfc3339("1970-01-01T00:00:00.000001Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(json_timestamp(&aligned), "1970-01-01T00:00:00.000001Z");
        // Chrono's year 0 is 1 BC, which PostgreSQL reads only with a suffix.
        let year_zero = chrono::NaiveDate::from_ymd_opt(0, 3, 4)
            .unwrap()
            .and_hms_micro_opt(5, 6, 7, 8)
            .unwrap()
            .and_utc();
        assert_eq!(json_timestamp(&year_zero), "0001-03-04T05:06:07.000008Z BC");
        let date = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(json_date(&date(2026, 1, 2)), "2026-01-02");
        assert_eq!(json_date(&date(0, 1, 1)), "0001-01-01 BC");
        assert_eq!(json_date(&date(-44, 3, 15)), "0045-03-15 BC");
        assert_eq!(json_date(&date(12_345, 6, 7)), "12345-06-07");
    }
}
