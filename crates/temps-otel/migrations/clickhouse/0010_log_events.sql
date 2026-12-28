-- SPDX-FileCopyrightText: 2024-2026 Temps Contributors
-- SPDX-License-Identifier: MIT OR Apache-2.0

-- Log events (ADR-016 phase 3): the logs apps send through OpenTelemetry or
-- Sentry, and the outbound connections the platform records. With ClickHouse
-- on, this table replaces the PostgreSQL otel_log_events hypertable for new
-- records. Records written there before ClickHouse was turned on stay there
-- until their retention removes them, and reads merge both stores meanwhile.
-- Container stdout/stderr is another system (ADR-047) and is not stored here.
--
--   ORDER BY (project_id, timestamp, record_id)
--     Every project-scoped read is "this project, newest first, maybe in a
--     window", which this key serves as one range read backwards. record_id
--     completes the row's identity for deduplication (below).
--
--   ENGINE = ReplacingMergeTree(_version)
--     A row written twice has the same key, so repeating an insert whose
--     outcome is unknown cannot store it twice. record_id is
--       - the first 16 bytes of the adapter's identity digest, for a record
--         that has one (Sentry): the same record re-sent, now or later, is
--         the same row
--       - otherwise a random id for this delivery plus the record's position
--         in it: the retries of one insert are the same rows, and two
--         identical log lines sent separately stay two rows. So does a batch
--         an exporter sends again
--     Merges run in the background, so reads deduplicate too (FINAL, or
--     LIMIT 1 BY record_id on the newest-first page).
--
--   project_id 0
--     No project: a record the platform observed about a workload that
--     belongs to none. Project ids start at 1, and project-scoped reads refuse
--     ids below 1, so such a row is only reachable through its workload.
--
--   timestamp DateTime64(6)
--     Microseconds, the precision of the PostgreSQL column it replaces.
--
--   Nullable columns
--     "Absent" and "empty" are different answers to a filter, and PostgreSQL
--     kept them apart. The nullable columns here are the ones where a sender
--     can produce either.
--
--   attributes, attribute_types
--     Values are the exact text the sender wrote (integers and decimals are
--     never rounded through a float), and attribute_types says which native
--     type each had.
--
--   order_time, order_seq
--     The Sentry SDK's own ordering of logs that share a timestamp:
--     attributes temps.sentry.timestamp and sentry.timestamp.sequence, encoded
--     at ingest as text that sorts the way the numbers do (see
--     storage/clickhouse/logs/numeric.rs).
--
--   Indexes
--     idx_trace     logs of one trace, whose time window is unknown
--     idx_workload  one workload's records, read without a project
--     idx_body      substring search: ngrams of the lowercased body, which is
--                   the expression the search filters on
--     idx_release   records of one release
--
--   TTL
--     Per row, like spans and metrics, stamped from
--     observability_retention.otel_logs_days. DateTime ends in 2106, and a
--     sender with a broken clock can claim any date, so the timestamp is
--     capped before the days are added: past the end the sum would wrap round
--     to the past and delete the row at once.
--
-- The executor strips whole-line comments and splits on semicolons, so no
-- statement or trailing comment below may contain a semicolon of its own.
CREATE TABLE IF NOT EXISTS log_events
(
    project_id              Int32,
    deployment_id           Nullable(Int32),
    service_name            LowCardinality(String),
    service_version         LowCardinality(Nullable(String)),
    deployment_environment  LowCardinality(Nullable(String)),
    timestamp               DateTime64(6, 'UTC') CODEC(Delta, ZSTD(1)),
    observed_timestamp      DateTime64(6, 'UTC') CODEC(Delta, ZSTD(1)),
    severity                LowCardinality(String),
    severity_text           LowCardinality(String),
    body                    String CODEC(ZSTD(3)),
    trace_id                Nullable(String) CODEC(ZSTD(1)),
    span_id                 Nullable(String) CODEC(ZSTD(1)),
    attributes              Map(LowCardinality(String), String) CODEC(ZSTD(3)),
    attribute_types         Map(LowCardinality(String), LowCardinality(String)) CODEC(ZSTD(1)),
    workload_kind           LowCardinality(Nullable(String)),
    workload_id             Nullable(Int64),
    order_time              Nullable(String) CODEC(ZSTD(1)),
    order_seq               Nullable(String) CODEC(ZSTD(1)),
    record_id               UInt128,
    batch_index             UInt32 CODEC(Delta, ZSTD(1)),
    _version                UInt64 CODEC(Delta, ZSTD(1)),
    retention_days          UInt16 DEFAULT 90,
    INDEX idx_trace     trace_id        TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_workload  workload_id     TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_release   service_version TYPE bloom_filter(0.01) GRANULARITY 1,
    INDEX idx_body      lowerUTF8(body) TYPE ngrambf_v1(3, 32768, 3, 0) GRANULARITY 1
)
ENGINE = ReplacingMergeTree(_version)
PARTITION BY toYYYYMM(timestamp)
ORDER BY (project_id, timestamp, record_id)
TTL toDateTime(least(timestamp, toDateTime64('2090-01-01 00:00:00', 6, 'UTC'))) + toIntervalDay(retention_days)
SETTINGS index_granularity = 8192;
