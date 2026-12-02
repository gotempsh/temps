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
use serde::Serialize;

/// A fixed-shape `INSERT` of rows passed as a `jsonb` array of objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRowsInsert {
    table: String,
    sql: String,
    shared_columns: usize,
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
        debug_assert_eq!(
            shared.len(),
            self.shared_columns,
            "one value per shared column"
        );
        let json = serde_json::to_string(rows).map_err(|error| JsonRowsInsertError::Encode {
            table: self.table.clone(),
            rows: rows.len(),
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

impl JsonRowsInsert {
    /// Like [`Self::statement`], for callers that already build one
    /// `Vec<Value>` per row: `rows[i][j]` is row `i`'s value for the `j`-th
    /// per-row column. Values convert with [`value_to_json`].
    pub fn statement_from_values(
        &self,
        shared: Vec<Value>,
        rows: &[Vec<Value>],
        row_columns: &[&str],
    ) -> Result<Statement, JsonRowsInsertError> {
        let encode_error = |reason: String| JsonRowsInsertError::Encode {
            table: self.table.clone(),
            rows: rows.len(),
            reason,
        };
        let mut objects = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            if row.len() != row_columns.len() {
                return Err(encode_error(format!(
                    "row {index} has {} values for {} columns",
                    row.len(),
                    row_columns.len()
                )));
            }
            let mut object = serde_json::Map::with_capacity(row.len());
            for (column, value) in row_columns.iter().zip(row) {
                let json = value_to_json(value)
                    .map_err(|reason| encode_error(format!("row {index}, {column}: {reason}")))?;
                object.insert((*column).to_string(), json);
            }
            objects.push(serde_json::Value::Object(object));
        }
        self.statement(shared, &objects)
    }
}

/// A bound value as the JSON `jsonb_populate_record` reads back into the
/// same column type: numbers and booleans as JSON, timestamps at microsecond
/// precision, floats through [`json_float`], `NULL`s as `null`. Kinds no
/// writer here binds (raw bytes, decimals, ...) are refused rather than
/// guessed at.
pub fn value_to_json(value: &Value) -> Result<serde_json::Value, String> {
    use serde_json::Value as Json;
    Ok(match value {
        Value::Bool(v) => v.map_or(Json::Null, Json::Bool),
        Value::TinyInt(v) => v.map_or(Json::Null, Json::from),
        Value::SmallInt(v) => v.map_or(Json::Null, Json::from),
        Value::Int(v) => v.map_or(Json::Null, Json::from),
        Value::BigInt(v) => v.map_or(Json::Null, Json::from),
        Value::TinyUnsigned(v) => v.map_or(Json::Null, Json::from),
        Value::SmallUnsigned(v) => v.map_or(Json::Null, Json::from),
        Value::Unsigned(v) => v.map_or(Json::Null, Json::from),
        Value::BigUnsigned(v) => v.map_or(Json::Null, Json::from),
        Value::Float(v) => v.map_or(Json::Null, |v| json_float(f64::from(v))),
        Value::Double(v) => v.map_or(Json::Null, json_float),
        Value::String(v) => v
            .as_ref()
            .map_or(Json::Null, |v| Json::String(v.as_ref().clone())),
        Value::Char(v) => v.map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Json(v) => v.as_ref().map_or(Json::Null, |v| v.as_ref().clone()),
        Value::ChronoDateTimeUtc(v) => v
            .as_ref()
            .map_or(Json::Null, |v| Json::String(json_timestamp(v))),
        Value::ChronoDateTimeWithTimeZone(v) => v.as_ref().map_or(Json::Null, |v| {
            Json::String(json_timestamp(&v.with_timezone(&chrono::Utc)))
        }),
        Value::ChronoDate(v) => v.as_ref().map_or(Json::Null, |v| {
            Json::String(v.format("%Y-%m-%d").to_string())
        }),
        Value::Uuid(v) => v
            .as_ref()
            .map_or(Json::Null, |v| Json::String(v.to_string())),
        Value::Array(_, None) => Json::Null,
        Value::Array(_, Some(items)) => Json::Array(
            items
                .iter()
                .map(value_to_json)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        other => return Err(format!("unsupported value kind {other:?}")),
    })
}

/// A float as a JSON value PostgreSQL reads back exactly: a number when it
/// is finite, otherwise the `'NaN'` / `'Infinity'` / `'-Infinity'` spelling
/// (JSON has no such numbers, and `serde_json` would write `null`).
pub fn json_float(value: f64) -> serde_json::Value {
    if value.is_finite() {
        serde_json::Value::from(value)
    } else if value.is_nan() {
        serde_json::Value::from("NaN")
    } else if value > 0.0 {
        serde_json::Value::from("Infinity")
    } else {
        serde_json::Value::from("-Infinity")
    }
}

/// A timestamp as JSON text with exactly the microsecond precision a
/// `timestamptz` stores, truncated the way a bound parameter is, so a value
/// that is part of a key compares equal whichever way it was written.
pub fn json_timestamp(value: &chrono::DateTime<chrono::Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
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
            Err(error) => {
                eprintln!("Skipping JSON rows insert test: {error}");
                return;
            }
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
                UNIQUE (name)
            )",
        )
        .await
        .expect("create probe table");

        let insert = JsonRowsInsert::new(
            "json_rows_insert_probe",
            &["at"],
            &["name", "code", "big", "flag", "doc", "ratio", "seen"],
        )
        .unwrap()
        .with_suffix("ON CONFLICT (name) DO NOTHING");
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let rows = [
            serde_json::json!({"name": "third", "code": 3, "big": 9_007_199_254_740_993_i64, "flag": true, "doc": {"k": [1, 2]}, "ratio": json_float(0.5)}),
            serde_json::json!({"name": "first", "code": null, "flag": null, "ratio": json_float(f64::NAN)}),
            serde_json::json!({"name": "second", "big": -1, "flag": false, "doc": "text", "ratio": json_float(f64::NEG_INFINITY), "seen": json_timestamp(&at)}),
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
        assert_eq!(names, ["third", "first", "second"], "array order kept");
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
        assert_eq!(ratios, ["0.5", "NaN", "-Infinity"]);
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
        assert_eq!(count, 3);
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

        let insert = JsonRowsInsert::new("events", &[], &["a", "b"]).unwrap();
        let ok = insert.statement_from_values(
            vec![],
            &[vec![Value::from(1i32), Value::from("x")]],
            &["a", "b"],
        );
        assert!(ok.is_ok());
        let short = insert.statement_from_values(vec![], &[vec![Value::from(1i32)]], &["a", "b"]);
        assert!(matches!(short, Err(JsonRowsInsertError::Encode { .. })));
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
    }
}
