// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::error::{EngineError, Result};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::info;

use super::{
    ClusterMemberInfo, ClusterMemberResult, ClusterMemberSpec, ExternalService, RuntimeEnvVar,
    ServiceConfig, ServiceType,
};

/// Default Docker image for pg_auto_failover cluster nodes.
pub const DEFAULT_CLUSTER_IMAGE: &str = "gotempsh/postgres-ha:18-bookworm-walg";

/// PostgreSQL HA cluster service using pg_auto_failover.
///
/// Topology:
///   - 1 monitor node (lightweight Postgres instance for orchestration)
///   - 1 primary node
///   - N replica nodes (default: 1)
///
/// Each member is a separate Docker container that can run on different worker nodes.
/// pg_autoctl handles replication setup, health monitoring, and automatic failover.
///
/// The service only builds member specifications and scripts; it never talks
/// to a Docker daemon itself. Members are created by the provider manager on
/// the engine of the node each one is placed on, so building it needs no
/// local Docker handle (a `--profile control-plane` server has none).
pub struct PostgresClusterService {
    name: String,
}

/// Configuration for a PostgreSQL HA cluster.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PostgresClusterConfig {
    /// Database name
    #[serde(default = "default_database")]
    pub database: String,
    /// Database username
    #[serde(default = "default_username")]
    pub username: String,
    /// Database password (auto-generated if not provided)
    pub password: Option<String>,
    /// Max connections per node
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    /// Number of replicas (default: 1)
    #[serde(default = "default_replicas")]
    pub replicas: u32,
    /// Docker image for cluster nodes
    pub docker_image: Option<String>,
    /// SSL mode between cluster members
    #[serde(default = "default_ssl_mode")]
    pub ssl_mode: String,
}

fn default_database() -> String {
    "postgres".to_string()
}
fn default_username() -> String {
    "postgres".to_string()
}
fn default_max_connections() -> u32 {
    100
}
fn default_replicas() -> u32 {
    1
}
fn default_ssl_mode() -> String {
    "prefer".to_string()
}

/// Parameter key holding the `autoctl_node` password (data node -> monitor).
pub const AUTOCTL_NODE_PASSWORD_PARAM: &str = "autoctl_node_password";
/// Parameter key holding the `pgautofailover_replicator` password
/// (standby -> primary streaming replication, `pg_rewind`, base backups).
pub const REPLICATION_PASSWORD_PARAM: &str = "replication_password";

/// Length of each generated cluster-internal secret.
const CLUSTER_SECRET_LEN: usize = 32;

/// Credentials pg_auto_failover's infrastructure roles authenticate with.
///
/// Clusters used to admit `autoctl_node` (monitor) and
/// `pgautofailover_replicator` (data nodes) with `trust` from `0.0.0.0/0`,
/// so any container that could reach a member port — including other
/// tenants' applications on the shared Docker network — could register or
/// drive failover on the monitor, or stream a physical copy of every
/// database. Both roles now authenticate with SCRAM-SHA-256 using these
/// generated secrets, which are stored only inside the service's encrypted
/// parameter blob (their keys end in `_password`, so API responses mask
/// them).
///
/// Secrets are ASCII alphanumeric by construction and validated as such on
/// load, so they can be embedded in a libpq URI and in the member shell
/// scripts without quoting or escaping.
#[derive(Clone, PartialEq, Eq)]
pub struct ClusterAuthSecrets {
    pub autoctl_node_password: String,
    pub replication_password: String,
}

impl std::fmt::Debug for ClusterAuthSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterAuthSecrets").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClusterAuthError {
    #[error("Cluster parameter '{key}' must be a non-empty alphanumeric string")]
    InvalidParameter { key: String },
    #[error("Both cluster infrastructure credentials must be present together")]
    IncompleteCredentials,
    #[error("Cluster service {service_id} not found")]
    ServiceNotFound { service_id: i32 },
    #[error("Failed to load cluster service {service_id}: {source}")]
    Database {
        service_id: i32,
        #[source]
        source: sea_orm::DbErr,
    },
    #[error("Failed to decrypt cluster service {service_id} configuration: {source}")]
    Decryption {
        service_id: i32,
        #[source]
        source: temps_core::EncryptionError,
    },
    #[error("Failed to parse cluster service {service_id} configuration: {source}")]
    Configuration {
        service_id: i32,
        #[source]
        source: serde_json::Error,
    },
}

impl ClusterAuthSecrets {
    /// Generate a fresh pair of secrets.
    pub fn generate() -> Self {
        Self {
            autoctl_node_password: generate_cluster_secret(),
            replication_password: generate_cluster_secret(),
        }
    }

    /// Read the secrets from a cluster's decrypted parameters.
    ///
    /// Returns `Ok(None)` when both keys are absent (a cluster created before
    /// SCRAM auth), and an error when a stored value is not a non-empty
    /// alphanumeric string — which would mean the blob was edited by hand
    /// and must not be spliced into a URI or script.
    pub fn from_parameters(
        parameters: &HashMap<String, serde_json::Value>,
    ) -> std::result::Result<Option<Self>, ClusterAuthError> {
        let read = |key: &str| -> std::result::Result<Option<String>, ClusterAuthError> {
            match parameters.get(key) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::String(value)) if is_valid_cluster_secret(value) => {
                    Ok(Some(value.clone()))
                }
                Some(_) => Err(ClusterAuthError::InvalidParameter {
                    key: key.to_string(),
                }),
            }
        };
        match (
            read(AUTOCTL_NODE_PASSWORD_PARAM)?,
            read(REPLICATION_PASSWORD_PARAM)?,
        ) {
            (Some(autoctl_node_password), Some(replication_password)) => Ok(Some(Self {
                autoctl_node_password,
                replication_password,
            })),
            (None, None) => Ok(None),
            _ => Err(ClusterAuthError::IncompleteCredentials),
        }
    }

    /// Write the secrets into a parameter map (to be encrypted and stored).
    pub fn insert_into(&self, parameters: &mut HashMap<String, serde_json::Value>) {
        parameters.insert(
            AUTOCTL_NODE_PASSWORD_PARAM.to_string(),
            serde_json::Value::String(self.autoctl_node_password.clone()),
        );
        parameters.insert(
            REPLICATION_PASSWORD_PARAM.to_string(),
            serde_json::Value::String(self.replication_password.clone()),
        );
    }

    /// Environment for [`PostgresClusterService::auth_hardening_command`]
    /// and the member containers.
    pub fn env(&self) -> HashMap<String, String> {
        HashMap::from([
            (
                "AUTOCTL_NODE_PASSWORD".to_string(),
                self.autoctl_node_password.clone(),
            ),
            (
                "REPLICATION_PASSWORD".to_string(),
                self.replication_password.clone(),
            ),
        ])
    }
}

/// Load a cluster's SCRAM secrets from its encrypted parameter blob.
///
/// `Ok(None)` for a cluster that has not been upgraded yet (its monitor still
/// admits `autoctl_node` without a password). Errors carry the service id.
pub async fn load_cluster_auth_secrets(
    db: &sea_orm::DatabaseConnection,
    encryption: &temps_core::EncryptionService,
    service_id: i32,
) -> std::result::Result<Option<ClusterAuthSecrets>, ClusterAuthError> {
    use sea_orm::EntityTrait;
    let service = temps_entities::external_services::Entity::find_by_id(service_id)
        .one(db)
        .await
        .map_err(|source| ClusterAuthError::Database { service_id, source })?
        .ok_or(ClusterAuthError::ServiceNotFound { service_id })?;
    let Some(encrypted) = service.config else {
        return Ok(None);
    };
    let decrypted = encryption
        .decrypt_string(&encrypted)
        .map_err(|source| ClusterAuthError::Decryption { service_id, source })?;
    let parameters: HashMap<String, serde_json::Value> = serde_json::from_str(&decrypted)
        .map_err(|source| ClusterAuthError::Configuration { service_id, source })?;
    ClusterAuthSecrets::from_parameters(&parameters)
}

/// libpq connection string the control plane uses to read the monitor
/// (`pgautofailover.node`).
///
/// `sslmode=require` keeps the socket encrypted even though the monitor's
/// certificate is self-signed. With SCRAM a forged endpoint observes only a
/// challenge-response exchange, never the password itself. `auth` is `None`
/// only for clusters that have not been upgraded yet, whose monitor still
/// admits `autoctl_node` without a password.
pub fn monitor_connection_string(
    host: &str,
    port: i32,
    auth: Option<&ClusterAuthSecrets>,
) -> String {
    let mut conn = format!(
        "host={host} port={port} user=autoctl_node dbname=pg_auto_failover \
         sslmode=require connect_timeout=3"
    );
    if let Some(auth) = auth {
        // Alphanumeric by construction: no libpq quoting needed.
        conn.push_str(" password=");
        conn.push_str(&auth.autoctl_node_password);
    }
    conn
}

/// `host` as it must appear in a `postgresql://` URI authority: an IPv6
/// literal is bracketed (RFC 3986), anything else is unchanged.
///
/// Cluster members advertise bare addresses (pg_autoctl `--hostname`, Docker
/// port bindings and libpq `host=` all take `fd00::10` as is), but in a URI
/// `user@fd00::10:6030` is unparsable: a data member given that monitor URI
/// could never register.
pub fn uri_host(host: &str) -> std::borrow::Cow<'_, str> {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        std::borrow::Cow::Owned(format!("[{host}]"))
    } else {
        std::borrow::Cow::Borrowed(host)
    }
}

/// The monitor URI a data node registers and connects with. It carries no
/// password: libpq reads the `autoctl_node` one from `~postgres/.pgpass`.
fn monitor_uri(monitor_hostname: &str, monitor_port: u16) -> String {
    format!(
        "postgresql://autoctl_node@{}:{}/pg_auto_failover",
        uri_host(monitor_hostname),
        monitor_port
    )
}

fn generate_cluster_secret() -> String {
    use rand::{distr::Alphanumeric, RngExt};
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(CLUSTER_SECRET_LEN)
        .map(char::from)
        .collect()
}

fn is_valid_cluster_secret(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric())
}

// ---------------------------------------------------------------------------
// SCRAM authentication for pg_auto_failover's infrastructure roles
// ---------------------------------------------------------------------------
//
// Each fragment is idempotent and shared by SCRAM-native member creation
// and the in-place upgrade the control plane runs against existing clusters.
// The upgrade uses `PostgresClusterService::auth_upgrade_command`; a restarted
// monitor preserves its volume's authentication until every peer is prepared.
// The upgrade runs them in
// the order of `AuthUpgradeStep::ORDER`: every password is distributed while
// the legacy `trust` rules still admit everyone, and only then are the rules
// switched to SCRAM, so no connection that is needed for replication or
// failover ever presents without a password.

/// Shell functions every member script uses to read and change its pg_autoctl
/// configuration while the keeper runs: `autoctl_config_run` (one
/// `config get|set` that survives the keeper rewriting the file under it) and
/// `autoctl_config_set` (store a value and read it back). Expect `PGDATA`.
///
/// pg_autoctl rewrites `pg_autoctl.cfg` in place -- truncate, then write, no
/// lock -- every time a running keeper reloads (`keeper_ensure_configuration`
/// calls `keeper_config_update`, which always writes the file), and every
/// `pg_autoctl config set` signals that reload. A one-shot `config get` or
/// `config set` that lands in the rewrite reads a half-written file and
/// fails with "Failed to find section pg_autoctl" (exit status 1, 2 or 12);
/// its own write can also be overwritten by the keeper's older copy. The
/// in-place upgrade runs several of these back to back against a live
/// keeper, so that failure alone proves nothing: retry it, at most 20 times,
/// verify what was stored, and only then report -- with pg_autoctl's own
/// message. pg_autoctl says "Failed to parse configuration file" whenever it
/// read an empty or cut file, and not for an unknown setting, a missing file
/// or one it may not read, which are reported at once. `config set` echoes
/// the value it stored, which can be a password, so stdout is captured into
/// `AUTOCTL_OUT` and never printed.
macro_rules! autoctl_config_helpers {
    () => {
        r#"autoctl_config_run() {
  local attempt=1 status err_file
  err_file=$(mktemp)
  while :; do
    status=0
    AUTOCTL_OUT=$(gosu postgres pg_autoctl config "$1" --pgdata "$PGDATA" "${@:2}" 2>"$err_file") || status=$?
    if [ "$status" -eq 0 ]; then
      rm -f "$err_file"
      return 0
    fi
    if [ "$attempt" -ge 20 ] || ! grep -q "Failed to parse configuration file" "$err_file"; then
      echo "temps: pg_autoctl config $1 ${2:-} exited $status after $attempt attempt(s) on $PGDATA:" >&2
      cat "$err_file" >&2
      rm -f "$err_file"
      return "$status"
    fi
    attempt=$((attempt + 1))
    sleep 0.25
  done
}
autoctl_config_set() {
  local key=$1 value=$2 attempt=1
  while :; do
    autoctl_config_run set "$key" "$value" || return 1
    autoctl_config_run get "$key" || return 1
    if [ "$AUTOCTL_OUT" = "$value" ]; then
      return 0
    fi
    if [ "$attempt" -ge 5 ]; then
      echo "temps: pg_autoctl config $key was overwritten by the running keeper $attempt times in a row on $PGDATA" >&2
      return 1
    fi
    attempt=$((attempt + 1))
    sleep 0.25
  done
}
"#
    };
}

/// The functions of `autoctl_config_helpers!`, for scripts assembled outside
/// this module.
pub(crate) const AUTOCTL_CONFIG_HELPERS: &str = autoctl_config_helpers!();

/// Monitor, prepare: record `scram-sha-256` as the auth method pg_autoctl
/// uses for rules it adds later, and set the `autoctl_node` password once
/// Postgres accepts connections. Expects `PGDATA`, `MONITOR_PORT` and
/// `AUTOCTL_NODE_PASSWORD`. Starts a background retry loop.
const MONITOR_PREPARE_SNIPPET: &str = concat!(
    autoctl_config_helpers!(),
    r#"autoctl_config_set postgresql.auth_method scram-sha-256 || true
(
  for _ in $(seq 1 120); do
    if printf '%s\n' "ALTER ROLE autoctl_node PASSWORD :'pw';" \
      | gosu postgres psql -X -q -p "$MONITOR_PORT" -d pg_auto_failover -v ON_ERROR_STOP=1 -v pw="$AUTOCTL_NODE_PASSWORD" >/dev/null 2>&1; then
      rm -f "${PGDATA%/*}/.temps-monitor-scram-initializing" || exit 1
      exit 0
    fi
    sleep 1
  done
  exit 1
) &"#
);

/// Monitor, enforce: rewrite every `trust` rule for `autoctl_node` (the
/// legacy `0.0.0.0/0` rules, and pg_auto_failover's own LAN rule on clusters
/// created with `--auth trust`) to `scram-sha-256`, and keep one
/// `0.0.0.0/0` / `::/0` SCRAM rule so data nodes on other hosts (WireGuard /
/// private addresses outside the detected LAN) can still register. Member
/// ports are only ever published on loopback or the node's private address.
/// Expects `PGDATA`.
const MONITOR_ENFORCE_SNIPPET: &str = r#"HBA="$PGDATA/pg_hba.conf"
if [ -f "$HBA" ]; then
  sed -i -E '/^[[:space:]]*host(ssl)?[[:space:]].*autoctl_node/ s/[[:space:]]trust([[:space:]]|$)/ scram-sha-256\1/' "$HBA"
  if ! grep -q 'autoctl_node.*0\.0\.0\.0/0' "$HBA" 2>/dev/null; then
    echo 'hostssl pg_auto_failover autoctl_node 0.0.0.0/0 scram-sha-256' >> "$HBA"
    echo 'hostssl pg_auto_failover autoctl_node ::/0 scram-sha-256' >> "$HBA"
  fi
  # PostgreSQL uses the first matching HBA rule. Keep permanent SCRAM
  # guards ahead of peer rules a legacy keeper may regenerate later.
  GUARDED_HBA=$(mktemp "$PGDATA/.temps-hba.XXXXXX")
  for CIDR in 0.0.0.0/0 ::/0; do
    for DATABASE in all; do
      printf 'hostnossl %s autoctl_node %s reject # Temps infrastructure authentication\n' "$DATABASE" "$CIDR"
      printf 'hostssl %s autoctl_node %s scram-sha-256 # Temps infrastructure authentication\n' "$DATABASE" "$CIDR"
    done
  done > "$GUARDED_HBA"
  sed '/# Temps infrastructure authentication$/d' "$HBA" >> "$GUARDED_HBA"
  mv "$GUARDED_HBA" "$HBA"
  chown postgres:postgres "$HBA"
  gosu postgres pg_ctl reload -D "$PGDATA" >/dev/null 2>&1 || true
fi"#;

/// Data node: write `~postgres/.pgpass` for `pgautofailover_replicator`.
/// libpq reads it for base backups, `pg_rewind` and the WAL receiver, so the
/// password never appears in a connection string. Must run before
/// `pg_autoctl create postgres`, which clones a standby from the primary.
/// Expects `REPLICATION_PASSWORD`.
const NODE_PGPASS_SNIPPET: &str = r#"PGPASS_FILE=/var/lib/postgresql/.pgpass
printf '*:*:*:pgautofailover_replicator:%s\n*:*:*:autoctl_node:%s\n' "$REPLICATION_PASSWORD" "$AUTOCTL_NODE_PASSWORD" > "$PGPASS_FILE"
chown postgres:postgres "$PGPASS_FILE"
chmod 600 "$PGPASS_FILE""#;

/// Data node, prepare: store the replication password and the SCRAM auth
/// method in pg_autoctl's config, remove any password from the configured
/// monitor URI, and set the replicator role password on whichever node is
/// primary (it replicates to the standbys). Expects `PGDATA`, `NODE_PORT`,
/// `AUTOCTL_NODE_PASSWORD` and `REPLICATION_PASSWORD`. Starts a background
/// retry loop.
///
/// The `autoctl_node` password lives only in `~postgres/.pgpass`
/// ([`NODE_PGPASS_SNIPPET`], always written before this runs), never in the
/// monitor URI: pg_autoctl logs that URI verbatim when it cannot reach the
/// monitor. Members configured by earlier versions had the password
/// injected into it; this rewrites their URI without it.
///
/// Every configuration change goes through `autoctl_config_helpers!`: during
/// the in-place upgrade the keeper is running and rewrites the file these
/// calls read, and a failed step has to say which setting failed and why.
///
/// During the in-place upgrade (`TEMPS_AUTH_UPGRADE=1`, see
/// [`PostgresClusterService::auth_upgrade_command`]), a standby that is still
/// taking its initial base backup has pg_autoctl configuration but no
/// database (`$PGDATA/PG_VERSION`) yet. It is not the primary and receives
/// every role from the primary with that backup, so it has nothing to set and
/// the loop exits 0 instead of waiting for a server that cannot start until
/// the backup completes. The entrypoint does not set the flag: there the loop
/// must keep waiting for `pg_autoctl run` to start PostgreSQL.
const NODE_PREPARE_SNIPPET: &str = concat!(
    autoctl_config_helpers!(),
    r#"if [ -f "$(gosu postgres pg_autoctl show file --pgdata "$PGDATA" --config 2>/dev/null)" ]; then
  autoctl_config_set replication.password "$REPLICATION_PASSWORD" || exit 1
  autoctl_config_set postgresql.auth_method scram-sha-256 || true
  autoctl_config_run get pg_autoctl.monitor || exit 1
  CURRENT_MONITOR=$AUTOCTL_OUT
  if [ -n "$CURRENT_MONITOR" ]; then
    WANTED_MONITOR=$(printf '%s' "$CURRENT_MONITOR" | sed -E "s#^(postgres(ql)?://autoctl_node):[^@]*@#\1@#")
    if [ "$WANTED_MONITOR" != "$CURRENT_MONITOR" ]; then
      autoctl_config_set pg_autoctl.monitor "$WANTED_MONITOR" || exit 1
    fi
  fi
fi
(
  for _ in $(seq 1 300); do
    if [ "${TEMPS_AUTH_UPGRADE:-}" = 1 ] && [ ! -f "$PGDATA/PG_VERSION" ]; then
      echo "temps: $PGDATA holds no database yet (standby awaiting its initial base backup); the replication password is set on the primary" >&2
      exit 0
    fi
    IN_RECOVERY=$(gosu postgres psql -X -At -p "$NODE_PORT" -d postgres -c "SELECT pg_is_in_recovery()" 2>/dev/null || true)
    if [ "$IN_RECOVERY" = "t" ]; then
      exit 0
    fi
    if [ "$IN_RECOVERY" = "f" ] && gosu postgres psql -X -At -p "$NODE_PORT" -d postgres -c "SELECT 1 FROM pg_roles WHERE rolname = 'pgautofailover_replicator'" 2>/dev/null | grep -q 1; then
      if printf '%s\n' "ALTER ROLE pgautofailover_replicator PASSWORD :'pw';" \
        | gosu postgres psql -X -q -p "$NODE_PORT" -d postgres -v ON_ERROR_STOP=1 -v pw="$REPLICATION_PASSWORD" >/dev/null 2>&1; then
        exit 0
      fi
    fi
    sleep 1
  done
  echo "temps: PostgreSQL on port $NODE_PORT did not accept local connections within 300s; the replication password was not confirmed on this member" >&2
  exit 1
) &"#
);

/// Data node, enforce: rewrite every `trust` rule for
/// `pgautofailover_replicator` (the legacy `0.0.0.0/0` rules and
/// pg_auto_failover's own per-peer rules on clusters created with
/// `--auth trust`) to `scram-sha-256`. pg_auto_failover's monitor
/// health-check rule (`pgautofailover_monitor`, scoped to the monitor's
/// address) is left as pg_auto_failover generates it. Expects `PGDATA`.
const NODE_ENFORCE_SNIPPET: &str = r#"HBA="$PGDATA/pg_hba.conf"
if [ -f "$HBA" ]; then
  sed -i -E '/^[[:space:]]*host(ssl)?[[:space:]].*pgautofailover_replicator/ s/[[:space:]]trust([[:space:]]|$)/ scram-sha-256\1/' "$HBA"
  # PostgreSQL uses the first matching HBA rule. Keep permanent SCRAM
  # guards ahead of peer rules a legacy keeper may regenerate later.
  GUARDED_HBA=$(mktemp "$PGDATA/.temps-hba.XXXXXX")
  for CIDR in 0.0.0.0/0 ::/0; do
    for DATABASE in all replication; do
      printf 'hostnossl %s pgautofailover_replicator %s reject # Temps infrastructure authentication\n' "$DATABASE" "$CIDR"
      printf 'hostssl %s pgautofailover_replicator %s scram-sha-256 # Temps infrastructure authentication\n' "$DATABASE" "$CIDR"
    done
  done > "$GUARDED_HBA"
  sed '/# Temps infrastructure authentication$/d' "$HBA" >> "$GUARDED_HBA"
  mv "$GUARDED_HBA" "$HBA"
  chown postgres:postgres "$HBA"
  gosu postgres pg_ctl reload -D "$PGDATA" >/dev/null 2>&1 || true
fi"#;

/// Data node: create/update the configured application superuser and its
/// database. Written through a quoted heredoc and run by psql with the
/// variables `app_user`, `app_password` and `app_db`; values are quoted by
/// psql (`:'var'`) and `format()` (`%I` / `%L`), never spliced as text, so
/// any user-chosen password is safe. `password_encryption` is pinned so
/// the stored password is always a SCRAM verifier.
///
/// `app_password` is read by psql itself from `POSTGRES_PASSWORD` (the
/// fixed backquoted `printenv` below), not passed as `-v app_password=...`:
/// a process's arguments are readable by every process in the container
/// through `/proc/<pid>/cmdline`, its environment is not. Backquote
/// expansion in `\set` works in every psql version (`\getenv` needs 15+).
///
/// psql still substitutes the password into the statements it sends, so
/// the session first switches off everything that would write their text
/// to the server log or to `pg_stat_statements` (a failed `ALTER ROLE`,
/// e.g. on `lock_timeout`, is logged with its statement by default), as
/// the restored-login path does.
macro_rules! app_user_sql {
    () => {
        r#"\set app_password `printenv POSTGRES_PASSWORD`
SET log_statement = 'none';
SET log_min_duration_statement = -1;
SET log_min_duration_sample = -1;
SET log_transaction_sample_rate = 0;
SET log_min_error_statement = 'panic';
SET pg_stat_statements.track_utility = off;
SET password_encryption = 'scram-sha-256';
SELECT format('CREATE ROLE %I LOGIN SUPERUSER', :'app_user')
WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'app_user')\gexec
SELECT format('ALTER ROLE %I WITH LOGIN SUPERUSER PASSWORD %L', :'app_user', :'app_password')\gexec
SELECT format('CREATE DATABASE %I OWNER %I', :'app_db', :'app_user')
WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = :'app_db')\gexec"#
    };
}
/// [`app_user_sql!`] as a constant, for the tests that pin its contents;
/// production embeds it through [`NODE_APP_USER_APPLY_FN`].
#[cfg(test)]
const APP_USER_SQL: &str = app_user_sql!();

/// Exit status of [`NODE_APP_USER_APPLY_FN`] (and of
/// [`PostgresClusterService::superuser_repair_command`]) when the member is a
/// standby: it is read-only, and the managed superuser reaches it from the
/// primary through replication.
pub const SUPERUSER_APPLY_STANDBY_EXIT: i64 = 3;
/// Exit status when PostgreSQL on the member does not accept local
/// connections yet (still starting, cloning, or down).
pub const SUPERUSER_APPLY_UNREACHABLE_EXIT: i64 = 4;
/// Exit status when PostgreSQL answered as a primary but the statements
/// failed. psql's own output is withheld: it can echo the statement, and the
/// statement carries the password.
pub const SUPERUSER_APPLY_FAILED_EXIT: i64 = 5;

/// Data node: shell function `temps_apply_app_user`, which creates or
/// updates the configured application superuser (`POSTGRES_USER` /
/// `POSTGRES_PASSWORD`) and its database (`POSTGRES_DB`) on this member,
/// once, if it is the primary. Expects `NODE_PORT`.
///
/// Returns 0 when applied, [`SUPERUSER_APPLY_STANDBY_EXIT`] on a standby,
/// [`SUPERUSER_APPLY_UNREACHABLE_EXIT`] when PostgreSQL does not answer and
/// [`SUPERUSER_APPLY_FAILED_EXIT`] when the statements failed. Shared by the
/// entrypoint's retry loop ([`NODE_APP_USER_LOOP`]) and the control plane's
/// repair ([`PostgresClusterService::superuser_repair_command`]), so both
/// run exactly the same SQL.
///
/// The SQL is a fixed, quoted heredoc (`<<'SQL_EOF'`): the shell expands
/// nothing in it. The user, password and database travel as psql variables
/// and are quoted by psql (`:'var'`) and by `format()` (`%I` identifier, `%L`
/// literal), so a password containing `'`, `$`, backticks or backslashes can
/// neither break nor extend the SQL. The file is made readable to the
/// `postgres` user `gosu` drops to (it is created 600 root:root), and psql's
/// output is discarded because an error can echo the statement.
///
/// Every psql call is bounded (`connect_timeout`, `lock_timeout`,
/// `statement_timeout` through `PGCONNECT_TIMEOUT` / `PGOPTIONS`), so a
/// statement queued behind a lock on `pg_authid` fails instead of stalling
/// the entrypoint loop or the control plane's repair; the next attempt
/// retries it.
const NODE_APP_USER_APPLY_FN: &str = concat!(
    r#"temps_apply_app_user() {
  local IN_RECOVERY SQL_FILE STATUS=0
  local PG_BOUNDS='-c lock_timeout=10s -c statement_timeout=30s'
  IN_RECOVERY=$(PGCONNECT_TIMEOUT=10 PGOPTIONS="$PG_BOUNDS" gosu postgres psql -X -At -p "$NODE_PORT" -d postgres -c 'SELECT pg_is_in_recovery()' 2>/dev/null || true)
  case "$IN_RECOVERY" in
    f) ;;
    t) return 3 ;;
    *) return 4 ;;
  esac
  SQL_FILE=$(mktemp /tmp/temps-app-user-XXXXXX.sql) || return 5
  cat > "$SQL_FILE" <<'SQL_EOF' || { rm -f "$SQL_FILE"; return 5; }
"#,
    app_user_sql!(),
    r#"
SQL_EOF
  chmod 644 "$SQL_FILE" || { rm -f "$SQL_FILE"; return 5; }
  PGCONNECT_TIMEOUT=10 PGOPTIONS="$PG_BOUNDS" gosu postgres psql -X -q -p "$NODE_PORT" -d postgres -v ON_ERROR_STOP=1 \
    -v app_user="$POSTGRES_USER" -v app_db="$POSTGRES_DB" \
    -f "$SQL_FILE" >/dev/null 2>&1 || STATUS=5
  rm -f "$SQL_FILE"
  return "$STATUS"
}"#
);

/// Data node, entrypoint: keep applying the managed superuser until it is
/// set on a primary. Starts a background job.
///
/// pg_auto_failover's initdb leaves the superuser without a password, so
/// every remote login fails until the password is set, and it can only be
/// set once PostgreSQL accepts connections, which on a fresh member is after
/// `pg_autoctl create` registered with the monitor and (for a standby)
/// cloned the primary. That takes as long as it takes: an image pull, a slow
/// monitor or a large base backup can push it past any fixed window. The
/// loop this replaces gave up silently after 60 attempts (about two
/// minutes); a primary that came up later was left without the password
/// while the service reported `running`. So this loop never gives up on a
/// node that may still become primary:
///
/// - not answering yet: retry with a backoff capped at 30 s, and say so in
///   the container log every few minutes;
/// - a standby: keep watching every 15 s. The role normally arrives through
///   replication, but if the password was never set on the old primary, or
///   this standby had not replayed it yet when it was promoted, the new
///   primary must set it itself, and this loop is still here to do it;
/// - a primary: apply it and stop.
///
/// The control plane checks the result independently (the cluster
/// readiness gate and the health monitor's self-heal), so a member restarted
/// after this loop ended is covered too. The password is never printed.
const NODE_APP_USER_LOOP: &str = r#"(
  ATTEMPT=0
  DELAY=2
  REPORTED_STANDBY=
  while :; do
    ATTEMPT=$((ATTEMPT + 1))
    APPLY_STATUS=0
    temps_apply_app_user || APPLY_STATUS=$?
    case "$APPLY_STATUS" in
      0)
        echo "temps: set the password of the managed superuser on this primary (attempt $ATTEMPT)" >&2
        exit 0
        ;;
      3)
        if [ -z "$REPORTED_STANDBY" ]; then
          echo "temps: this member is a standby; the managed superuser arrives from the primary, and is set here if this member is promoted" >&2
          REPORTED_STANDBY=1
        fi
        DELAY=15
        ;;
      *)
        if [ $((ATTEMPT % 10)) -eq 1 ]; then
          echo "temps: cannot set the password of the managed superuser yet (PostgreSQL on port $NODE_PORT: status $APPLY_STATUS, attempt $ATTEMPT); retrying until it accepts connections" >&2
        fi
        DELAY=$((DELAY * 2))
        if [ "$DELAY" -gt 30 ]; then DELAY=30; fi
        ;;
    esac
    sleep "$DELAY"
  done
) &"#;

/// Data node, application auth: choose the method of the application
/// catch-all rules (`host`/`hostssl all all 0.0.0.0/0` and `::/0`).
///
/// A `scram-sha-256` rule refuses a role whose stored password is an MD5
/// hash, while an `md5` rule accepts both MD5 and SCRAM verifiers (it then
/// performs SCRAM). Without the plaintext a stored MD5 hash cannot be
/// rehashed, so the rules are only switched to `scram-sha-256` once no
/// login role stores an MD5 hash; otherwise they are kept (or put back) at
/// `md5` and the reason is logged. pg_auto_failover writes
/// `password_encryption = '<--auth method>'`, so roles on SCRAM-native
/// members are SCRAM; MD5 hashes only appear from restored dumps or
/// explicit `password_encryption = md5`.
///
/// Must run after [`NODE_ENFORCE_SNIPPET`]: both rewrite `pg_hba.conf`.
/// Expects `PGDATA` and `NODE_PORT`. Starts a background job that exits 0
/// once the rules are decided (keeping `md5` is a decision), and 1 when
/// PostgreSQL never answered, so nothing was decided: the member keeps its
/// current rules, and an upgrade waiting on the job must not record the
/// cluster as converged. The entrypoint does not wait on it. During the
/// upgrade a member with no database yet exits 0, for the reason given on
/// [`NODE_PREPARE_SNIPPET`]: its base backup brings the primary's rules.
const NODE_APP_AUTH_SNIPPET: &str = r#"gosu postgres sh -s -- "$PGDATA" "$NODE_PORT" "${TEMPS_AUTH_UPGRADE:-}" <<'TEMPS_APP_AUTH' &
  set -eu
  PGDATA=$1
  NODE_PORT=$2
  TEMPS_AUTH_UPGRADE=$3
  HBA="$PGDATA/pg_hba.conf"
  APP_RULE='^([[:space:]]*host(ssl)?[[:space:]]+all[[:space:]]+all[[:space:]]+(0\.0\.0\.0/0|::/0)[[:space:]]+)(md5|scram-sha-256)([[:space:]]|$)'
  for _ in $(seq 1 300); do
    if [ "${TEMPS_AUTH_UPGRADE:-}" = 1 ] && [ ! -f "$PGDATA/PG_VERSION" ]; then
      echo "temps: $PGDATA holds no database yet (standby awaiting its initial base backup); it takes the primary's pg_hba rules with that backup" >&2
      exit 0
    fi
    MD5_ROLES=$(psql -X -At -p "$NODE_PORT" -d postgres -c "SELECT count(*) FROM pg_authid WHERE rolcanlogin AND rolpassword LIKE 'md5%'" 2>/dev/null || true)
    case "$MD5_ROLES" in
      ''|*[!0-9]*) sleep 1; continue ;;
    esac
    if [ "$MD5_ROLES" = 0 ]; then
      APP_AUTH=scram-sha-256
    else
      APP_AUTH=md5
      echo "temps: keeping md5 for the application pg_hba rules on port $NODE_PORT: $MD5_ROLES login role(s) store an MD5 password hash, which scram-sha-256 would refuse; reset those passwords with password_encryption = scram-sha-256 and restart this member to switch" >&2
    fi
    if [ -f "$HBA" ]; then
      exec 9>>/tmp/temps-fence.lock
      flock -w 15 9 || exit 1
      APP_HBA=$(mktemp "$PGDATA/.temps-hba-app.XXXXXX")
      sed -E "s#${APP_RULE}#\\1${APP_AUTH}\\5#" "$HBA" > "$APP_HBA"
      if ! cmp -s "$HBA" "$APP_HBA"; then
        cat "$APP_HBA" > "$HBA"
        pg_ctl reload -D "$PGDATA" >/dev/null 2>&1 || true
        echo "temps: application pg_hba rules on port $NODE_PORT now use $APP_AUTH" >&2
      fi
      rm -f "$APP_HBA"
    fi
    exit 0
  done
  echo "temps: application pg_hba rules left unchanged: PostgreSQL on port $NODE_PORT did not accept local connections" >&2
  exit 1
TEMPS_APP_AUTH"#;

/// Where the cluster image installs PostgreSQL's binaries. pg_autoctl runs
/// `pg_basebackup` from the directory of the `pg_ctl` it uses, by absolute
/// path, so this is the copy every standby clone goes through.
const PG_BINDIR_GLOB: &str = "/usr/lib/postgresql/*/bin";

/// Suffix of a real PostgreSQL binary once Temps' wrapper is in its place.
const REAL_PG_BASEBACKUP_SUFFIX: &str = ".temps-real";

/// Where every data node keeps its data (pg_autoctl's `--pgdata`).
pub const NODE_PGDATA: &str = "/var/lib/postgresql/pgdata";

/// Shell function of both wrappers: fail, saying why, unless this user can
/// remove everything in the data directory `$1` and the directory itself.
///
/// pg_autoctl rejoins a demoted primary with `pg_rewind`, else with a full
/// copy: `pg_basebackup` into a separate directory, then it removes the data
/// directory and moves the copy in its place. Its removal stops at the first
/// entry it cannot remove, after deleting everything before it: a directory
/// left owned by root (a WAL-G run as root created
/// `pg_wal/walg_data/walg_archive_status`) left the member with a data
/// directory gutted and no way back, every later attempt failing the same
/// way (F-ha-21). `pg_rewind` fails part way on the same entries, after
/// rewriting files. Checked before either starts, nothing is touched.
const PGDATA_REMOVABLE_GUARD: &str = r#"temps_removable() {
  [ -d "$1" ] || return 0
  parent=$(dirname "$1")
  if [ ! -w "$parent" ]; then
    echo "temps: refusing to let pg_autoctl replace $1: $(id -un) cannot write $parent, so the directory could not be replaced" >&2
    return 1
  fi
  foreign=$(find "$1" -xdev ! -user "$(id -u)" -print 2>&1) || {
    echo "temps: refusing to let pg_autoctl replace $1: cannot list it to check it can be removed: $foreign" >&2
    return 1
  }
  if [ -n "$foreign" ]; then
    echo "temps: refusing to let pg_autoctl replace $1: these entries are not owned by $(id -un), so removing the directory would stop half way and leave this member without data. Temps gives them back to $(id -un) while the member waits to rejoin, and on its next start:" >&2
    printf '%s\n' "$foreign" | head -n 5 >&2
    return 1
  fi
  return 0
}
"#;

/// `pg_basebackup`'s wrapper: a fast checkpoint for every base backup, and,
/// when the copy is to replace the data directory (`--pgdata` elsewhere),
/// the [`PGDATA_REMOVABLE_GUARD`] before copying.
///
/// pg_autoctl clones a standby (the initial standby of a new cluster, a
/// member added later, a node rebuilt after a failover) with
/// `pg_basebackup` and offers no option for the checkpoint mode, so the
/// backup waits for a *spread* checkpoint on the primary first. On an empty
/// database that wait took about 96 s while the copy itself took under one;
/// for that whole window the primary sits in `wait_primary` with no standby
/// to fail over to. `--checkpoint=fast` makes the primary checkpoint
/// immediately.
const PG_BASEBACKUP_WRAPPER_BODY: &str = r#"target=""
prev=""
for arg in "$@"; do
  case "$prev" in -D|--pgdata) target=$arg ;; esac
  case "$arg" in --pgdata=*) target=${arg#--pgdata=} ;; -D?*) target=${arg#-D} ;; esac
  prev=$arg
done
if [ -n "$target" ] && [ "$target" != "$PGDATA_DIR" ]; then
  temps_removable "$PGDATA_DIR" || exit 1
fi
exec "$REAL" --checkpoint=fast "$@"
"#;

/// `pg_rewind`'s wrapper: rewind only a data directory PostgreSQL is
/// stopped on (`pg_ctl status` exit 3) and that passes the
/// [`PGDATA_REMOVABLE_GUARD`]. A directory that is no longer a data
/// directory (`pg_ctl status` exit 4, what a gutted one reports) is refused
/// too, so pg_autoctl falls back to a full copy.
const PG_REWIND_WRAPPER_BODY: &str = r#"target=""
prev=""
for arg in "$@"; do
  case "$prev" in -D|--target-pgdata) target=$arg ;; esac
  case "$arg" in --target-pgdata=*) target=${arg#--target-pgdata=} ;; esac
  prev=$arg
done
if [ -n "$target" ]; then
  "$PG_CTL" status -D "$target" >/dev/null 2>&1
  status=$?
  case "$status" in
    3) ;;
    4)
      echo "temps: not rewinding $target: it is not a complete data directory (pg_ctl status exit 4); a full copy replaces it" >&2
      exit 1
      ;;
    *)
      echo "temps: not rewinding $target: PostgreSQL is not stopped on it (pg_ctl status exit $status)" >&2
      exit 1
      ;;
  esac
  temps_removable "$target" || exit 1
fi
exec "$REAL" "$@"
"#;

/// Data node, before pg_autoctl starts: put Temps' wrapper in place of
/// `pg_basebackup` ([`PG_BASEBACKUP_WRAPPER_BODY`]) and `pg_rewind`
/// ([`PG_REWIND_WRAPPER_BODY`]), the two binaries pg_autoctl rejoins and
/// clones members with. pg_autoctl runs them from the directory of the
/// `pg_ctl` it uses, by absolute path, so the wrapper is what it runs.
///
/// The real binary is moved aside once and the wrapper written in its
/// place, so it is idempotent across container restarts (the container
/// filesystem survives them) and a restart installs a newer wrapper. The
/// moved-aside binary decides whether a directory is handled, not the
/// command itself, so a stop between the move and the wrapper's install is
/// repaired on the next start instead of leaving the node without the
/// command. Runs as root, before `pg_autoctl create`.
fn rejoin_binary_wrappers_snippet(bindir_glob: &str, pgdata: &str) -> String {
    let wrapper = |name: &str, body: &str| {
        format!(
            r#"    {name})
      {{
        printf '#!/bin/sh\n# Installed by Temps before pg_autoctl starts.\nREAL='"'"'%s'"'"'\nPG_CTL='"'"'%s'"'"'\nPGDATA_DIR='"'"'%s'"'"'\n' "$REAL" "$BIN/pg_ctl" '{pgdata}'
        cat <<'TEMPS_WRAPPER_EOF'
{guard}{body}TEMPS_WRAPPER_EOF
      }} > "$BB.temps-wrapper" ;;
"#,
            guard = PGDATA_REMOVABLE_GUARD,
        )
    };
    format!(
        r#"for BIN in {bindir_glob}; do
  for NAME in pg_basebackup pg_rewind; do
  BB="$BIN/$NAME"
  REAL="$BB{suffix}"
  if [ ! -e "$REAL" ]; then
    [ -f "$BB" ] || continue
    mv "$BB" "$REAL" || {{ echo "temps: could not move $BB aside; so it stays unguarded" >&2; continue; }}
  fi
  case "$NAME" in
{basebackup}{rewind}  esac
  chmod 755 "$BB.temps-wrapper"
  mv "$BB.temps-wrapper" "$BB"
  done
done"#,
        suffix = REAL_PG_BASEBACKUP_SUFFIX,
        basebackup = wrapper("pg_basebackup", PG_BASEBACKUP_WRAPPER_BODY),
        rewind = wrapper("pg_rewind", PG_REWIND_WRAPPER_BODY),
    )
}

/// Removes pg_autoctl's pidfile left behind by an unclean stop.
///
/// pg_autoctl writes it under `/tmp/pg_autoctl/<PGDATA path>/pg_autoctl.pid`
/// (e.g. `/tmp/pg_autoctl/var/lib/postgresql/monitor/pg_autoctl.pid`), and
/// the container's `/tmp` survives a restart. The previous
/// `rm -f /tmp/pg_autoctl/*.pid /tmp/pg_autoctl/*/*.pid` only reached two
/// levels, so after a host reboot or Docker daemon restart the new PID 1 found
/// "an instance already running with PID 1" — itself — and the member
/// crash-looped forever. Runs before `pg_autoctl run`, when nothing can own it.
const STALE_PIDFILE_CLEANUP: &str =
    "find /tmp/pg_autoctl -type f -name '*.pid' -delete 2>/dev/null || true";

/// One phase of the in-place SCRAM upgrade of a running cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthUpgradeStep {
    /// Set the `autoctl_node` password on the monitor (rules unchanged).
    MonitorPrepare,
    /// On every data node: `.pgpass`, pg_autoctl config, monitor URI and
    /// (on the primary) the replicator password (rules unchanged).
    NodePrepare,
    /// On every data node: switch replicator rules to SCRAM, and the
    /// application catch-all rules too once no login role stores an MD5
    /// hash (see [`NODE_APP_AUTH_SNIPPET`]).
    NodeEnforce,
    /// On the monitor: switch `autoctl_node` rules to SCRAM.
    MonitorEnforce,
}

impl AuthUpgradeStep {
    /// The order the steps must run in across the whole cluster.
    pub const ORDER: [AuthUpgradeStep; 4] = [
        AuthUpgradeStep::MonitorPrepare,
        AuthUpgradeStep::NodePrepare,
        AuthUpgradeStep::NodeEnforce,
        AuthUpgradeStep::MonitorEnforce,
    ];

    /// Whether this step runs on the monitor (otherwise on every data node).
    pub fn targets_monitor(self) -> bool {
        matches!(
            self,
            AuthUpgradeStep::MonitorPrepare | AuthUpgradeStep::MonitorEnforce
        )
    }
}

impl PostgresClusterService {
    pub fn new(name: String) -> Self {
        Self { name }
    }

    /// Container name for the monitor member.
    fn monitor_container_name(&self) -> String {
        temps_providers_core::externalsvc::naming::postgres_cluster_monitor_container_name(
            &self.name,
        )
    }

    /// Container name for a data node member by ordinal.
    fn node_container_name(&self, ordinal: i32) -> String {
        temps_providers_core::externalsvc::naming::postgres_cluster_member_container_name(
            &self.name, ordinal,
        )
    }

    /// Parse cluster config from ServiceConfig parameters.
    fn parse_config(config: &ServiceConfig) -> Result<PostgresClusterConfig> {
        let cluster_config: PostgresClusterConfig =
            serde_json::from_value(config.parameters.clone()).map_err(|e| {
                EngineError::invalid_value("PostgreSQL", format!("Invalid cluster config: {}", e))
            })?;
        Ok(cluster_config)
    }

    /// Build environment variables for the monitor container.
    ///
    /// `monitor_hostname` is the address the monitor advertises to data nodes.
    /// For remote workers this is the WireGuard/private IP; for local it is the container name.
    /// `monitor_port` is the port the monitor listens on (inside the container).
    fn monitor_env(
        &self,
        monitor_hostname: &str,
        monitor_port: u16,
        auth: &ClusterAuthSecrets,
    ) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("MONITOR_HOSTNAME".to_string(), monitor_hostname.to_string());
        env.insert("MONITOR_PORT".to_string(), monitor_port.to_string());
        env.insert(
            "AUTOCTL_NODE_PASSWORD".to_string(),
            auth.autoctl_node_password.clone(),
        );
        env
    }

    /// Build environment variables for a data node container.
    ///
    /// `monitor_port` is the port the monitor listens on (the mapped host port
    /// when using bridge networking, or the container port with host networking).
    /// `node_port` is the port this node will listen on.
    // Member network coordinates and credential bundle are intentionally explicit.
    #[allow(clippy::too_many_arguments)]
    fn node_env(
        &self,
        config: &PostgresClusterConfig,
        monitor_hostname: &str,
        monitor_port: u16,
        node_hostname: &str,
        node_port: u16,
        node_name: &str,
        auth: &ClusterAuthSecrets,
    ) -> HashMap<String, String> {
        let mut env = auth.env();
        env.insert("NODE_HOSTNAME".to_string(), node_hostname.to_string());
        env.insert("NODE_PORT".to_string(), node_port.to_string());
        env.insert("NODE_NAME".to_string(), node_name.to_string());
        // No password in the URI: pg_autoctl prints the monitor URI
        // verbatim in some error paths (and it would sit in the container's
        // environment and pg_autoctl's configuration). libpq takes the
        // `autoctl_node` password from `~postgres/.pgpass`, which
        // `NODE_PGPASS_SNIPPET` writes before pg_autoctl first connects.
        env.insert(
            "MONITOR_URI".to_string(),
            monitor_uri(monitor_hostname, monitor_port),
        );
        env.insert("POSTGRES_USER".to_string(), config.username.clone());
        env.insert(
            "POSTGRES_PASSWORD".to_string(),
            config
                .password
                .clone()
                .unwrap_or_else(super::postgres::generate_password),
        );
        env.insert("POSTGRES_DB".to_string(), config.database.clone());
        env
    }

    /// Command that runs one [`AuthUpgradeStep`] inside an already-running
    /// member container (`docker exec`, as root).
    ///
    /// The container's own environment supplies `MONITOR_PORT` /
    /// `NODE_PORT`; the caller must pass [`ClusterAuthSecrets::env`] as the
    /// exec environment. The command waits for its retry loop, so it returns
    /// once the step has converged (or the loop gave up), and exits non-zero
    /// when the role password could not be set on a node that needs it.
    pub fn auth_upgrade_command(step: AuthUpgradeStep) -> Vec<String> {
        let (pgdata, body) = match step {
            AuthUpgradeStep::MonitorPrepare => {
                ("/var/lib/postgresql/monitor", MONITOR_PREPARE_SNIPPET)
            }
            AuthUpgradeStep::MonitorEnforce => {
                ("/var/lib/postgresql/monitor", MONITOR_ENFORCE_SNIPPET)
            }
            AuthUpgradeStep::NodePrepare => ("/var/lib/postgresql/pgdata", NODE_PREPARE_SNIPPET),
            AuthUpgradeStep::NodeEnforce => ("/var/lib/postgresql/pgdata", NODE_ENFORCE_SNIPPET),
        };
        let mut script = vec![
            "set -e".to_string(),
            // `set -e` ends the script on a failing command, and several of
            // them discard their own output. Name the command so a non-zero
            // exit is never an empty string for the control plane to report.
            r#"trap 'echo "temps: upgrade step stopped at line $LINENO: $BASH_COMMAND" >&2' ERR"#
                .to_string(),
            format!("PGDATA={pgdata}"),
            // Lets the shared snippets tell this exec from the entrypoint.
            "TEMPS_AUTH_UPGRADE=1".to_string(),
        ];
        if matches!(
            step,
            AuthUpgradeStep::MonitorPrepare | AuthUpgradeStep::NodePrepare
        ) {
            // Preserve legacy entrypoints' initialization guard on restart,
            // while asking pg_autoctl for its actual XDG config location.
            // A standby still taking its initial base backup has the config
            // but no `$PGDATA` directory yet; creating one would collide with
            // the backup that pg_autoctl moves into place, so it is skipped.
            script.push(
                r#"CONFIG_FILE=$(gosu postgres pg_autoctl show file --pgdata "$PGDATA" --config)
if [ ! -f "$CONFIG_FILE" ]; then
  echo "temps: pg_autoctl configuration file \"$CONFIG_FILE\" for $PGDATA does not exist; this member is not initialized" >&2
  exit 1
fi
if [ -d "$PGDATA" ] && [ "$CONFIG_FILE" != "$PGDATA/pg_autoctl.cfg" ] && [ ! -e "$PGDATA/pg_autoctl.cfg" ]; then
  ln -s "$CONFIG_FILE" "$PGDATA/pg_autoctl.cfg"
  chown -h postgres:postgres "$PGDATA/pg_autoctl.cfg"
fi"#
                .to_string(),
            );
        }
        if step == AuthUpgradeStep::NodePrepare {
            script.push(NODE_PGPASS_SNIPPET.to_string());
        }
        script.push(body.to_string());
        if step == AuthUpgradeStep::NodeEnforce {
            // Runs after the infrastructure rewrite (never concurrently with
            // it) and is waited for so the step returns converged. Keeping
            // `md5` is a logged decision and exits 0; a member whose
            // PostgreSQL never answered exits 1 so the step fails and the
            // cluster is not marked converged (it is retried next start).
            script.push(NODE_APP_AUTH_SNIPPET.to_string());
            script.push("wait $!".to_string());
        }
        if matches!(
            step,
            AuthUpgradeStep::MonitorPrepare | AuthUpgradeStep::NodePrepare
        ) {
            // Propagate the retry loop's outcome (it exits 1 on timeout).
            script.push("wait $!".to_string());
            // Existing keepers must load the new monitor/replication secrets
            // before any peer switches its HBA from trust to SCRAM.
            script.push(
                "gosu postgres pg_autoctl reload --pgdata \"$PGDATA\" >/dev/null".to_string(),
            );
        }
        vec!["bash".to_string(), "-c".to_string(), script.join("\n")]
    }

    /// Command that sets the managed superuser's password (and creates the
    /// role and database if missing) once, inside a running data node
    /// (`docker exec`, as root). Used by the control plane when it cannot
    /// log in with the stored credentials.
    ///
    /// The container's own environment supplies `NODE_PORT`; the caller
    /// passes [`Self::superuser_repair_env`] as the exec environment, so the
    /// stored credentials, not whatever the container was created with, are
    /// applied, and the password never appears in the command line. Exits 0
    /// when applied, or with [`SUPERUSER_APPLY_STANDBY_EXIT`],
    /// [`SUPERUSER_APPLY_UNREACHABLE_EXIT`] or [`SUPERUSER_APPLY_FAILED_EXIT`]
    /// and a one-line reason on stderr that never contains the password.
    pub fn superuser_repair_command() -> Vec<String> {
        let script = [
            NODE_APP_USER_APPLY_FN,
            r#"APPLY_STATUS=0
temps_apply_app_user || APPLY_STATUS=$?
case "$APPLY_STATUS" in
  0) ;;
  3) echo "temps: this member is a standby (in recovery); the managed superuser can only be set on the primary" >&2 ;;
  4) echo "temps: PostgreSQL on port $NODE_PORT is not accepting local connections" >&2 ;;
  *) echo "temps: PostgreSQL on port $NODE_PORT refused the statements that set the managed superuser '$POSTGRES_USER' (psql output withheld: it can contain the password)" >&2 ;;
esac
exit "$APPLY_STATUS""#,
        ]
        .join("\n");
        vec!["bash".to_string(), "-c".to_string(), script]
    }

    /// Exec environment for [`Self::superuser_repair_command`].
    pub fn superuser_repair_env(
        username: &str,
        password: &str,
        database: &str,
    ) -> HashMap<String, String> {
        HashMap::from([
            ("POSTGRES_USER".to_string(), username.to_string()),
            ("POSTGRES_PASSWORD".to_string(), password.to_string()),
            ("POSTGRES_DB".to_string(), database.to_string()),
        ])
    }

    /// Build the startup command for the monitor container.
    ///
    /// The hostname is passed via the `MONITOR_HOSTNAME` environment variable
    /// so that it can be set to the worker node's WireGuard/private address
    /// when the monitor runs on a remote node.
    fn monitor_command(&self) -> Vec<String> {
        // The entrypoint script handles:
        // 1. pg_autoctl create monitor (if not initialized), with SCRAM auth
        // 2. Install SCRAM HBA + the role password on first creation, or
        //    resume an interrupted creation marked on the persistent volume.
        //    Existing volumes retain their authentication on restart: legacy
        //    peers must receive credentials through the staged cluster-wide
        //    upgrade before the monitor can stop accepting trust connections.
        // 3. Remove stale pidfile (prevents "already running with PID 1" on restart)
        // 4. pg_autoctl run
        //
        // Runs as the `postgres` user because pg_ctl refuses to run as root.
        vec![
            "bash".to_string(),
            "-c".to_string(),
            [
                "set -e",
                "PGDATA=/var/lib/postgresql/monitor",
                r#"AUTH_PENDING="${PGDATA%/*}/.temps-monitor-scram-initializing""#,
                "chown -R postgres:postgres /var/lib/postgresql",
                "if ! gosu postgres pg_autoctl config get --pgdata \"$PGDATA\" postgresql.pgdata >/dev/null 2>&1; then",
                "  touch \"$AUTH_PENDING\"",
                "  gosu postgres pg_autoctl create monitor \\",
                "    --pgdata \"$PGDATA\" \\",
                "    --pgport \"$MONITOR_PORT\" \\",
                "    --hostname \"$MONITOR_HOSTNAME\" \\",
                "    --auth scram-sha-256 \\",
                "    --ssl-self-signed;",
                "fi",
                "if [ -f \"$AUTH_PENDING\" ]; then",
                MONITOR_ENFORCE_SNIPPET,
                MONITOR_PREPARE_SNIPPET,
                "fi",
                STALE_PIDFILE_CLEANUP,
                "exec gosu postgres pg_autoctl run --pgdata \"$PGDATA\"",
            ]
            .join("\n"),
        ]
    }

    /// Build the startup command for a data node container.
    fn node_command(&self) -> Vec<String> {
        // The entrypoint script handles:
        // 1. Launch a background HBA patcher that waits for pg_hba.conf to appear
        //    and immediately adds SCRAM entries for replication connections.
        //    This MUST run concurrently with pg_autoctl create because the FSM
        //    transition (primary → catchingup) happens inside `create` before
        //    the command returns — sequential patching is too late.
        // 2. pg_autoctl create postgres (if not initialized) — connects to monitor
        // 3. Remove stale pidfile (prevents "already running with PID 1" on restart)
        // 4. pg_autoctl run — keeps running, handles replication and failover
        //
        // Runs as the `postgres` user because pg_ctl refuses to run as root.
        let fast_checkpoint = rejoin_binary_wrappers_snippet(PG_BINDIR_GLOB, NODE_PGDATA);
        let startup_guard = crate::postgres::project_login::cluster_start_guard_installer();
        vec![
            "bash".to_string(),
            "-c".to_string(),
            [
                "PGDATA=/var/lib/postgresql/pgdata",
                "chown -R postgres:postgres /var/lib/postgresql",
                // Before `create` clones a standby: see the snippet.
                fast_checkpoint.as_str(),
                startup_guard.as_str(),
                // Background HBA patcher: polls for pg_hba.conf and patches it
                // as soon as it exists. pg_auto_failover only generates
                // replication rules for peer addresses it resolves itself,
                // which misses members reached over WireGuard/private
                // addresses, so pgautofailover_replicator gets explicit
                // rules — SCRAM-authenticated (password in ~/.pgpass, see
                // NODE_PGPASS_SNIPPET), never `trust`. This MUST run
                // concurrently with pg_autoctl create because the FSM
                // transition (primary → catchingup) happens inside `create`
                // before the command returns — sequential patching is too late.
                "(",
                "  while true; do",
                "    HBA=\"$PGDATA/pg_hba.conf\"",
                "    if [ -f \"$HBA\" ]; then",
                "      if ! grep -q 'pgautofailover_replicator.*0\\.0\\.0\\.0/0' \"$HBA\" 2>/dev/null; then",
                "        echo 'hostssl replication pgautofailover_replicator 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'hostssl replication pgautofailover_replicator ::/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'host replication pgautofailover_replicator 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'host replication pgautofailover_replicator ::/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'hostssl all pgautofailover_replicator 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'hostssl all pgautofailover_replicator ::/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'host all pgautofailover_replicator 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'host all pgautofailover_replicator ::/0 scram-sha-256' >> \"$HBA\"",
                "        gosu postgres pg_ctl reload -D \"$PGDATA\" 2>/dev/null || true",
                "      fi",
                // Application + tooling user access (ADR-011 follow-up):
                // pg_auto_failover only auto-generates pg_hba rules for
                // its infrastructure users (pgautofailover_replicator,
                // pgautofailover_monitor) and a `<self>:<self> trust`
                // line that lets a node connect to itself. Every other
                // caller — sibling cluster members, control-plane health
                // probes, the Browse Data UI, app containers on the
                // overlay, the auto-provisioned `temps_explorer`
                // read-only user, any future per-tenant role we add —
                // gets "no pg_hba.conf entry for host X, user Y" until
                // we open it explicitly.
                //
                // We add ONE catch-all SCRAM rule rather than a per-user
                // entry so future roles work without a code change.
                // Auth is still password-protected; the rule just
                // says "if the role exists and the password matches,
                // let it in from anywhere on the network the cluster
                // already trusts". pg_autoctl's `--auth scram-sha-256`
                // sets `password_encryption = 'scram-sha-256'`, and the
                // app user below is explicitly hashed with SCRAM.
                // NODE_APP_AUTH_SNIPPET puts the rules back to md5 if a
                // login role stores an MD5 hash (e.g. a standby cloned
                // from a legacy primary, or a restored dump).
                //
                // Non-TLS `host` rules stay: linked apps receive a
                // POSTGRES_URL without `sslmode`, and drivers whose
                // default is no TLS (node-postgres, JDBC) would be
                // refused by `hostnossl ... reject`.
                //
                // Order matters in pg_hba — the replicator rules above
                // this block and pg_auto_failover's auto-generated
                // monitor health-check rule match first.
                "      if ! grep -Eq '^host all all 0\\.0\\.0\\.0/0 (md5|scram-sha-256)' \"$HBA\" 2>/dev/null; then",
                "        echo 'hostssl all all 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'hostssl all all ::/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'host all all 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "        echo 'host all all ::/0 scram-sha-256' >> \"$HBA\"",
                "        gosu postgres pg_ctl reload -D \"$PGDATA\" 2>/dev/null || true",
                "      fi",
                "      break",
                "    fi",
                "    sleep 0.5",
                "  done",
                ") &",
                // Separate background loop: ensure the configured app user
                // exists with the configured password, idempotently. It
                // runs beside `pg_autoctl create`/`run` because PostgreSQL
                // is not listening yet, and it never gives up while this
                // member may still become primary: see NODE_APP_USER_LOOP.
                // `password_encryption` is pinned so the app user always
                // stores a SCRAM verifier, which the `scram-sha-256`
                // catch-all rule above requires.
                NODE_APP_USER_APPLY_FN,
                NODE_APP_USER_LOOP,
                NODE_PGPASS_SNIPPET,
                "if ! gosu postgres pg_autoctl config get --pgdata \"$PGDATA\" postgresql.pgdata >/dev/null 2>&1; then",
                "  gosu postgres pg_autoctl create postgres \\",
                "    --pgdata \"$PGDATA\" \\",
                "    --pgport \"$NODE_PORT\" \\",
                "    --hostname \"$NODE_HOSTNAME\" \\",
                "    --name \"$NODE_NAME\" \\",
                "    --auth scram-sha-256 \\",
                "    --ssl-self-signed \\",
                "    --monitor \"$MONITOR_URI\";",
                "fi",
                NODE_PREPARE_SNIPPET,
                NODE_ENFORCE_SNIPPET,
                NODE_APP_AUTH_SNIPPET,
                STALE_PIDFILE_CLEANUP,
                "exec gosu postgres pg_autoctl run --pgdata \"$PGDATA\"",
            ]
            .join("\n"),
        ]
    }
}

/// Docker-free, static metadata about this engine.
///
/// The parameter schema is generated from the input-config type and
/// depends on nothing at runtime, so it must be reachable without
/// constructing a service instance — a control plane with no local
/// Docker daemon still has to serve it to the console.
impl PostgresClusterService {
    /// JSON Schema describing this engine's creation parameters.
    pub fn parameter_schema() -> Option<serde_json::Value> {
        let schema = schemars::schema_for!(PostgresClusterConfig);
        serde_json::to_value(schema).ok()
    }
}

#[async_trait]
impl ExternalService for PostgresClusterService {
    async fn init(&self, _config: ServiceConfig) -> Result<HashMap<String, String>> {
        // Cluster services use init_cluster instead
        Err(EngineError::failed(
            &self.name,
            "Use init_cluster for PostgresClusterService — standalone init not supported",
        ))
    }

    async fn health_check(&self) -> Result<bool> {
        // Cluster health is checked per-member by the ExternalServiceManager
        Ok(true)
    }

    fn get_type(&self) -> ServiceType {
        ServiceType::Postgres
    }

    fn get_name(&self) -> String {
        format!("postgres-cluster-{}", self.name)
    }

    fn get_connection_info(&self) -> Result<String> {
        // Connection info is generated from cluster members by the manager
        Ok(format!(
            "postgres-cluster-{} (use cluster endpoint)",
            self.name
        ))
    }

    async fn cleanup(&self) -> Result<()> {
        Ok(())
    }

    fn get_parameter_schema(&self) -> Option<serde_json::Value> {
        Self::parameter_schema()
    }

    async fn start(&self) -> Result<()> {
        // Cluster start is managed per-member
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        // Cluster stop is managed per-member
        Ok(())
    }

    async fn remove(&self) -> Result<()> {
        // Cluster removal is managed per-member
        Ok(())
    }

    fn get_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let mut env = HashMap::new();
        let user = parameters.get("username").cloned().unwrap_or_default();
        let password = parameters.get("password").cloned().unwrap_or_default();
        let database = parameters.get("database").cloned().unwrap_or_default();

        // For clusters, connection info includes all data node hosts
        env.insert("POSTGRES_USER".to_string(), user);
        env.insert("POSTGRES_PASSWORD".to_string(), password);
        env.insert("POSTGRES_DATABASE".to_string(), database);

        Ok(env)
    }

    fn get_docker_environment_variables(
        &self,
        parameters: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        self.get_environment_variables(parameters)
    }

    fn get_runtime_env_definitions(&self) -> Vec<RuntimeEnvVar> {
        vec![
            RuntimeEnvVar {
                name: "POSTGRES_URL".to_string(),
                description: "Multi-host PostgreSQL connection string with failover support, for \
                              libpq-family drivers (psycopg, asyncpg, pgx, postgres.js)"
                    .to_string(),
                example: crate::app_connection::ha_app_url(
                    "user",
                    "pass",
                    &[("host1", 5432), ("host2", 5432)],
                    "db",
                ),
                sensitive: true,
            },
            RuntimeEnvVar {
                name: crate::app_connection::PRIMARY_URL_ENV.to_string(),
                description: "Single-host connection string for drivers that cannot parse a \
                              multi-host URL (node-postgres). Best effort: points at the \
                              member the monitor reported as primary when the deployment \
                              started, or at the first member, possibly a read-only standby, \
                              when the monitor could not tell. It does not follow a failover, \
                              so redeploy after one"
                    .to_string(),
                example: crate::app_connection::single_host_app_url(
                    "user", "pass", "host1", 5432, "db",
                ),
                sensitive: true,
            },
            RuntimeEnvVar {
                name: crate::app_connection::CONNECT_TIMEOUT_ENV.to_string(),
                description: "Seconds libpq and pgx wait for one host before trying the next"
                    .to_string(),
                example: crate::app_connection::CONNECT_TIMEOUT_SECS.to_string(),
                sensitive: false,
            },
            RuntimeEnvVar {
                name: "POSTGRES_HOST".to_string(),
                description: "Comma-separated list of PostgreSQL cluster hosts".to_string(),
                example: "host1,host2".to_string(),
                sensitive: false,
            },
            RuntimeEnvVar {
                name: "POSTGRES_PORT".to_string(),
                description: "PostgreSQL port".to_string(),
                example: "5432".to_string(),
                sensitive: false,
            },
        ]
    }

    fn get_local_address(&self, _service_config: ServiceConfig) -> Result<String> {
        Ok("localhost:5432".to_string())
    }

    fn get_effective_address(&self, _service_config: ServiceConfig) -> Result<(String, String)> {
        // For clusters, the effective address is the primary — but this is dynamic
        Ok((self.monitor_container_name(), "5432".to_string()))
    }

    fn get_docker_container_name(&self) -> String {
        self.monitor_container_name()
    }

    fn get_docker_internal_port(&self) -> String {
        "5432".to_string()
    }

    // -----------------------------------------------------------------------
    // Cluster-specific methods
    // -----------------------------------------------------------------------

    fn supports_cluster(&self) -> bool {
        true
    }

    fn valid_cluster_roles(&self) -> Vec<&'static str> {
        // Source of truth: the ClusterRole enum. Order matches insertion
        // order callers expect (monitor first, then data nodes).
        vec![
            super::ClusterRole::Monitor.as_str(),
            super::ClusterRole::Primary.as_str(),
            super::ClusterRole::Replica.as_str(),
        ]
    }

    async fn init_cluster(
        &self,
        config: ServiceConfig,
        members: Vec<ClusterMemberSpec>,
    ) -> Result<Vec<ClusterMemberResult>> {
        let _cluster_config = Self::parse_config(&config)?;
        // Always use the HA image for cluster members — the standalone
        // postgres-walg image does not contain pg_auto_failover / pg_autoctl.
        let image = DEFAULT_CLUSTER_IMAGE;

        info!(
            "Initializing PostgreSQL HA cluster '{}' with {} members (image: {})",
            self.name,
            members.len(),
            image
        );

        let mut results = Vec::new();

        // Find the monitor member — must be initialized first
        let monitor = members
            .iter()
            .find(|m| m.role == "monitor")
            .ok_or_else(|| {
                EngineError::invalid_input(
                    &self.name,
                    "Cluster must have exactly one monitor member",
                )
            })?;

        let _monitor_hostname = monitor
            .hostname
            .as_deref()
            .unwrap_or(&self.monitor_container_name());

        // Create monitor container
        let monitor_container_name = self.monitor_container_name();
        info!("Creating monitor container: {}", monitor_container_name);

        let monitor_result = ClusterMemberResult {
            ordinal: monitor.ordinal,
            role: "monitor".to_string(),
            container_id: String::new(), // Filled by the manager after remote/local creation
            container_name: monitor_container_name.clone(),
            port: Some(5432),
            status: "provisioning".to_string(),
        };
        results.push(monitor_result);

        // Create data node containers (primary first, then replicas)
        // pg_auto_failover automatically assigns primary to the first registered node
        let mut data_nodes: Vec<&ClusterMemberSpec> =
            members.iter().filter(|m| m.role != "monitor").collect();
        // Sort: primary first, then replicas by ordinal
        data_nodes.sort_by(|a, b| {
            let a_is_primary = if a.role == "primary" { 0 } else { 1 };
            let b_is_primary = if b.role == "primary" { 0 } else { 1 };
            a_is_primary
                .cmp(&b_is_primary)
                .then(a.ordinal.cmp(&b.ordinal))
        });

        for node in &data_nodes {
            let container_name = self.node_container_name(node.ordinal);
            info!(
                "Creating data node container: {} (role: {}, ordinal: {})",
                container_name, node.role, node.ordinal
            );

            let node_result = ClusterMemberResult {
                ordinal: node.ordinal,
                role: node.role.clone(),
                container_id: String::new(),
                container_name,
                port: Some(5432),
                status: "provisioning".to_string(),
            };
            results.push(node_result);
        }

        Ok(results)
    }

    fn cluster_connection_string(
        &self,
        members: &[ClusterMemberInfo],
        config: &ServiceConfig,
    ) -> Result<String> {
        let cluster_config = Self::parse_config(config)?;

        let data_nodes: Vec<&ClusterMemberInfo> = members
            .iter()
            .filter(|m| m.role != "monitor" && m.status == "running")
            .collect();

        if data_nodes.is_empty() {
            return Err(EngineError::failed(
                &self.name,
                "No running data nodes in cluster",
            ));
        }

        let password = cluster_config.password.unwrap_or_default();

        // ADR-011: when every data node carries an FQDN that resolves via
        // the per-node DNS resolver (`*.temps.local`), collapse the multi-host
        // libpq workaround into a single VIP. Failover then becomes
        // a DNS-records flip — apps' next connection (or libpq's automatic
        // retry) lands on whatever the current primary is, with no
        // redeploy. The records are owned by the per-cluster reconciler
        // (Phase 4) and refreshed every few seconds.
        let all_fqdn = data_nodes
            .iter()
            .all(|m| m.hostname.ends_with(".temps.local"));

        let connection_string = if all_fqdn {
            // Use the per-service VIP. Picks any healthy data node by
            // multi-A round-robin; libpq + target_session_attrs lands
            // writes on the primary.
            //
            // Port: read off the first member. Members listen on their own
            // ports today, so this only reaches every member once they share
            // one.
            let vip = format!("{}.temps.local", self.name);
            crate::app_connection::ha_app_url(
                &cluster_config.username,
                &password,
                &[(vip.as_str(), data_nodes[0].port)],
                &cluster_config.database,
            )
        } else {
            // Legacy / single-host fallback: emit the explicit multi-host
            // libpq string. Used when DNS isn't wired (no `temps.local`
            // suffix on member hostnames) — typically integration tests
            // or pre-DNS deployments.
            let hosts: Vec<(&str, i32)> = data_nodes
                .iter()
                .map(|n| (n.hostname.as_str(), n.port))
                .collect();
            crate::app_connection::ha_app_url(
                &cluster_config.username,
                &password,
                &hosts,
                &cluster_config.database,
            )
        };

        Ok(connection_string)
    }

    fn get_cluster_docker_image(&self) -> (String, String) {
        (DEFAULT_CLUSTER_IMAGE.to_string(), "18-bookworm".to_string())
    }
}

/// Build `RemoteServiceCreateParams`-compatible data for a cluster member.
/// This is called by `ExternalServiceManager` when dispatching member creation
/// to remote worker nodes via the agent API.
#[derive(Clone)]
pub struct ClusterMemberCreateParams {
    pub container_name: String,
    pub image: String,
    pub environment: HashMap<String, String>,
    pub command: Option<Vec<String>>,
    pub container_port: u16,
    pub volume_path: String,
    /// Per-member cgroup limits. Defaults to unlimited; populated by the
    /// manager from the cluster's `ServiceConfig::parameters`.`resources`
    /// block so every member of a HA cluster ends up with the same caps.
    pub resource_limits: super::ServiceResourceLimits,
}

impl PostgresClusterService {
    /// Build creation parameters for a specific cluster member.
    ///
    /// * `monitor_hostname` — address the monitor advertises (host IP or container name)
    /// * `monitor_port` — port the monitor listens on (the host-mapped port)
    /// * `member_port` — port this member will listen on inside its container
    /// * `resource_limits` — cgroup limits applied to every member (monitor + data nodes)
    /// * `auth` — SCRAM secrets for the infrastructure roles (see [`ClusterAuthSecrets`])
    ///
    /// The manager uses these to create containers locally or via the agent.
    #[allow(clippy::too_many_arguments)]
    pub fn build_member_params(
        &self,
        member: &ClusterMemberSpec,
        config: &PostgresClusterConfig,
        monitor_hostname: &str,
        monitor_port: u16,
        member_port: u16,
        resource_limits: super::ServiceResourceLimits,
        auth: &ClusterAuthSecrets,
    ) -> ClusterMemberCreateParams {
        use std::str::FromStr;
        // Unknown roles fall through the wildcard arm (treated as a data
        // node) — matches old behaviour. Validation at the create-service
        // boundary is what actually rejects garbage roles.
        let role = super::ClusterRole::from_str(&member.role).ok();
        match role {
            Some(super::ClusterRole::Monitor) => ClusterMemberCreateParams {
                container_name: self.monitor_container_name(),
                // Always use the HA image — parameter_strategies may fill in the
                // standalone postgres-walg image which lacks pg_autoctl.
                image: DEFAULT_CLUSTER_IMAGE.to_string(),
                environment: self.monitor_env(monitor_hostname, member_port, auth),
                command: Some(self.monitor_command()),
                container_port: member_port,
                volume_path: "/var/lib/postgresql".to_string(),
                resource_limits,
            },
            // primary | replica | unknown → data-node setup; pg_auto_failover
            // elects which is which at runtime, so we only need one branch.
            _ => {
                let fallback_hostname = self.node_container_name(member.ordinal);
                let node_hostname = member.hostname.as_deref().unwrap_or(&fallback_hostname);
                // Register the pg_autoctl node under the same name as the
                // docker container, so the Cluster Health view (which is
                // populated from pg_autoctl) matches the Cluster Members
                // view (populated from `service_members.container_name`)
                // line-for-line. The previous `node-{ordinal}` scheme
                // collided when an ordinal was reused after a delete: the
                // monitor kept the old "node-2" identity while temps was
                // already calling the new container "postgres-e3m4-N".
                let node_name = self.node_container_name(member.ordinal);

                ClusterMemberCreateParams {
                    container_name: self.node_container_name(member.ordinal),
                    // Always use the HA image — see monitor comment above.
                    image: DEFAULT_CLUSTER_IMAGE.to_string(),
                    environment: self.node_env(
                        config,
                        monitor_hostname,
                        monitor_port,
                        node_hostname,
                        member_port,
                        &node_name,
                        auth,
                    ),
                    command: Some(self.node_command()),
                    container_port: member_port,
                    volume_path: "/var/lib/postgresql".to_string(),
                    resource_limits,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_auth() -> ClusterAuthSecrets {
        ClusterAuthSecrets {
            autoctl_node_password: "MonitorSecret0123456789abcdefABCD".to_string(),
            replication_password: "ReplicaSecret0123456789abcdefABCD".to_string(),
        }
    }

    /// No pg_hba rule may admit pg_auto_failover's infrastructure roles with
    /// `trust`, and pg_autoctl must never be initialised with `--auth trust`.
    fn assert_no_trust_for_infrastructure_roles(script: &str) {
        assert!(!script.contains("--auth trust"), "{script}");
        for line in script.lines() {
            let is_rule = line.contains("echo '") && line.contains(">> \"$HBA\"");
            if is_rule
                && (line.contains("autoctl_node") || line.contains("pgautofailover_replicator"))
            {
                assert!(
                    !line.contains(" trust"),
                    "infrastructure role admitted with trust: {line}"
                );
            }
        }
    }

    #[test]
    fn generated_cluster_secrets_are_long_alphanumeric_and_distinct() {
        let a = ClusterAuthSecrets::generate();
        let b = ClusterAuthSecrets::generate();
        for secret in [&a.autoctl_node_password, &a.replication_password] {
            assert_eq!(secret.len(), CLUSTER_SECRET_LEN);
            assert!(secret.chars().all(|c| c.is_ascii_alphanumeric()));
        }
        assert_ne!(a.autoctl_node_password, a.replication_password);
        assert_ne!(a, b);
    }

    #[test]
    fn cluster_secrets_round_trip_through_parameters() {
        let auth = test_auth();
        let mut params = HashMap::new();
        assert_eq!(ClusterAuthSecrets::from_parameters(&params).unwrap(), None);
        auth.insert_into(&mut params);
        assert_eq!(
            ClusterAuthSecrets::from_parameters(&params).unwrap(),
            Some(auth.clone())
        );
        // A partial credential pair must not rotate an existing password.
        params.remove(REPLICATION_PASSWORD_PARAM);
        assert!(matches!(
            ClusterAuthSecrets::from_parameters(&params),
            Err(ClusterAuthError::IncompleteCredentials)
        ));
    }

    #[test]
    fn cluster_secrets_reject_values_unsafe_for_uri_or_shell() {
        for bad in [
            serde_json::json!(""),
            serde_json::json!("has space"),
            serde_json::json!("quote'd"),
            serde_json::json!("at@sign"),
            serde_json::json!(42),
        ] {
            let mut params = HashMap::new();
            test_auth().insert_into(&mut params);
            params.insert(AUTOCTL_NODE_PASSWORD_PARAM.to_string(), bad.clone());
            assert!(
                ClusterAuthSecrets::from_parameters(&params).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn cluster_secret_parameter_names_are_masked_in_api_responses() {
        // `ExternalServiceManager::is_sensitive_parameter` masks every key
        // ending in `_password`; keep the names inside that convention.
        assert!(AUTOCTL_NODE_PASSWORD_PARAM.ends_with("_password"));
        assert!(REPLICATION_PASSWORD_PARAM.ends_with("_password"));
    }

    #[test]
    fn monitor_connection_string_carries_password_only_when_provisioned() {
        let legacy = monitor_connection_string("127.0.0.1", 6100, None);
        assert!(legacy.contains("user=autoctl_node"));
        assert!(legacy.contains("sslmode=require"));
        assert!(!legacy.contains("password="));

        let auth = test_auth();
        let scram = monitor_connection_string("127.0.0.1", 6100, Some(&auth));
        assert!(scram.contains("sslmode=require"));
        assert!(scram.ends_with(&format!("password={}", auth.autoctl_node_password)));
    }

    #[test]
    fn auth_upgrade_steps_distribute_passwords_before_enforcing() {
        let order = AuthUpgradeStep::ORDER;
        let position = |step| order.iter().position(|s| *s == step).unwrap();
        assert!(position(AuthUpgradeStep::MonitorPrepare) < position(AuthUpgradeStep::NodeEnforce));
        assert!(position(AuthUpgradeStep::NodePrepare) < position(AuthUpgradeStep::NodeEnforce));
        assert!(position(AuthUpgradeStep::NodePrepare) < position(AuthUpgradeStep::MonitorEnforce));
        assert!(position(AuthUpgradeStep::NodeEnforce) < position(AuthUpgradeStep::MonitorEnforce));

        let script = |step| PostgresClusterService::auth_upgrade_command(step)[2].clone();
        // Prepare steps never touch pg_hba; enforce steps only touch pg_hba.
        assert!(!script(AuthUpgradeStep::MonitorPrepare).contains("pg_hba"));
        assert!(!script(AuthUpgradeStep::NodePrepare).contains("pg_hba"));
        assert!(script(AuthUpgradeStep::NodeEnforce).contains("pg_hba"));
        assert!(script(AuthUpgradeStep::MonitorEnforce).contains("pg_hba"));
        // Prepare steps wait for their retry loop so failures surface.
        assert!(script(AuthUpgradeStep::NodePrepare).contains("wait $!"));
        assert!(script(AuthUpgradeStep::MonitorPrepare).contains("wait $!"));
        assert!(script(AuthUpgradeStep::NodePrepare).contains(".pgpass"));
        assert!(
            script(AuthUpgradeStep::MonitorEnforce).contains("PGDATA=/var/lib/postgresql/monitor")
        );
        assert!(script(AuthUpgradeStep::NodeEnforce).contains("PGDATA=/var/lib/postgresql/pgdata"));
        // Secrets come from the exec environment, never the command line.
        for step in order {
            let cmd = script(step);
            assert!(!cmd.contains(&test_auth().autoctl_node_password));
            assert!(!cmd.contains(&test_auth().replication_password));
        }
    }

    /// The legacy-rule rewrite must turn every `trust` rule for the
    /// infrastructure roles into SCRAM and leave every other rule alone.
    #[test]
    fn hba_rewrite_converts_only_infrastructure_trust_rules() {
        let sed_for = |snippet: &str| -> String {
            let line = snippet
                .lines()
                .find(|l| l.trim_start().starts_with("sed -i -E"))
                .expect("snippet rewrites pg_hba");
            line.trim().to_string()
        };
        let monitor_sed = sed_for(MONITOR_ENFORCE_SNIPPET);
        let node_sed = sed_for(NODE_ENFORCE_SNIPPET);
        let Ok(output) = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                r#"set -e
sed --version 2>/dev/null | grep -q GNU || exit 3
HBA=$(mktemp)
cat > "$HBA" <<'EOF'
local   all             all                                     trust
host    all             all             127.0.0.1/32            trust
hostssl "pg_auto_failover" "autoctl_node" 172.26.0.0/16 trust # Auto-generated by pg_auto_failover
hostssl pg_auto_failover autoctl_node 0.0.0.0/0 trust
hostssl replication pgautofailover_replicator 0.0.0.0/0 trust
host all pgautofailover_replicator ::/0 trust
hostssl "postgres" "pgautofailover_replicator" 172.26.0.4/32 trust # Auto-generated by pg_auto_failover
hostssl all "pgautofailover_monitor" 172.26.0.2/32 trust # Auto-generated by pg_auto_failover
hostssl all all 0.0.0.0/0 md5
EOF
{monitor_sed}
{node_sed}
cat "$HBA"
rm -f "$HBA""#
            ))
            .output()
        else {
            eprintln!("bash unavailable; skipping pg_hba rewrite test");
            return;
        };
        // `sed -i` differs between GNU and BSD; the snippets target the GNU
        // sed in the Debian member image. Skip where it is not available.
        if !output.status.success() {
            eprintln!(
                "GNU sed unavailable; skipping pg_hba rewrite test: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let hba = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = hba.lines().collect();
        assert_eq!(
            lines[0],
            "local   all             all                                     trust"
        );
        assert_eq!(
            lines[1],
            "host    all             all             127.0.0.1/32            trust"
        );
        assert_eq!(
            lines[2],
            "hostssl \"pg_auto_failover\" \"autoctl_node\" 172.26.0.0/16 scram-sha-256 # Auto-generated by pg_auto_failover"
        );
        assert_eq!(
            lines[3],
            "hostssl pg_auto_failover autoctl_node 0.0.0.0/0 scram-sha-256"
        );
        assert_eq!(
            lines[4],
            "hostssl replication pgautofailover_replicator 0.0.0.0/0 scram-sha-256"
        );
        assert_eq!(
            lines[5],
            "host all pgautofailover_replicator ::/0 scram-sha-256"
        );
        assert!(lines[6].contains("172.26.0.4/32 scram-sha-256 # Auto-generated"));
        // pg_auto_failover's own health-check rule is left as generated.
        assert!(lines[7].ends_with("172.26.0.2/32 trust # Auto-generated by pg_auto_failover"));
        assert_eq!(lines[8], "hostssl all all 0.0.0.0/0 md5");
    }

    #[test]
    fn test_container_naming() {
        let service = PostgresClusterService::new("my-db".to_string());

        assert_eq!(service.monitor_container_name(), "postgres-my-db-monitor");
        assert_eq!(service.node_container_name(1), "postgres-my-db-1");
        assert_eq!(service.node_container_name(2), "postgres-my-db-2");
    }

    #[test]
    fn test_valid_cluster_roles() {
        let service = PostgresClusterService::new("test".to_string());
        assert!(service.supports_cluster());
        assert_eq!(
            service.valid_cluster_roles(),
            vec!["monitor", "primary", "replica"]
        );
    }

    #[test]
    fn test_parse_cluster_config_defaults() {
        let config = ServiceConfig {
            name: "test".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({}),
        };
        let cluster_config = PostgresClusterService::parse_config(&config).unwrap();
        assert_eq!(cluster_config.database, "postgres");
        assert_eq!(cluster_config.username, "postgres");
        assert_eq!(cluster_config.max_connections, 100);
        assert_eq!(cluster_config.replicas, 1);
    }

    #[test]
    fn test_parse_cluster_config_custom() {
        let config = ServiceConfig {
            name: "test".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "database": "myapp",
                "username": "admin",
                "password": "secret123",
                "replicas": 2,
                "max_connections": 200
            }),
        };
        let cluster_config = PostgresClusterService::parse_config(&config).unwrap();
        assert_eq!(cluster_config.database, "myapp");
        assert_eq!(cluster_config.username, "admin");
        assert_eq!(cluster_config.password, Some("secret123".to_string()));
        assert_eq!(cluster_config.replicas, 2);
        assert_eq!(cluster_config.max_connections, 200);
    }

    #[test]
    fn test_cluster_connection_string() {
        let service = PostgresClusterService::new("test".to_string());

        let members = vec![
            ClusterMemberInfo {
                role: "monitor".to_string(),
                hostname: "10.100.0.1".to_string(),
                port: 5432,
                status: "running".to_string(),
            },
            ClusterMemberInfo {
                role: "primary".to_string(),
                hostname: "10.100.0.2".to_string(),
                port: 5432,
                status: "running".to_string(),
            },
            ClusterMemberInfo {
                role: "replica".to_string(),
                hostname: "10.100.0.3".to_string(),
                port: 5432,
                status: "running".to_string(),
            },
        ];

        let config = ServiceConfig {
            name: "test".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({
                "database": "myapp",
                "username": "admin",
                "password": "secret"
            }),
        };

        let conn_str = service
            .cluster_connection_string(&members, &config)
            .unwrap();

        // Monitor should NOT be in the connection string
        assert!(!conn_str.contains("10.100.0.1"));
        // Both data nodes should be present
        assert!(conn_str.contains("10.100.0.2:5432"));
        assert!(conn_str.contains("10.100.0.3:5432"));
        // Should have multi-host format with failover
        assert!(conn_str.contains("target_session_attrs=read-write"));
        assert!(conn_str.starts_with("postgresql://admin:secret@"));
    }

    #[cfg(unix)]
    #[test]
    fn restarting_an_initialized_monitor_preserves_existing_authentication() {
        use std::os::unix::fs::PermissionsExt;
        // Execute the actual entrypoint with isolated command stubs and a
        // temporary volume. No Docker daemon or operator resources are touched.
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for command in ["chown", "rm"] {
            let path = bin.join(command);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let gosu = bin.join("gosu");
        std::fs::write(
            &gosu,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$COMMAND_LOG"
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(gosu, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The command generator never contacts Docker; use an HTTP client
        // constructor that does not require a local socket to exist.
        let service = PostgresClusterService::new("test".into());
        let script = service.monitor_command()[2].replace(
            "/var/lib/postgresql/monitor",
            dir.path().join("monitor").to_str().unwrap(),
        );
        let pgdata = dir.path().join("monitor");
        std::fs::create_dir(&pgdata).unwrap();
        // Include a partially prepared legacy volume: setting auth_method
        // earlier in an interrupted upgrade does not prove peers are ready.
        for auth_method in ["trust", "scram-sha-256"] {
            let hba = format!("hostssl all autoctl_node 0.0.0.0/0 {auth_method}\n");
            std::fs::write(pgdata.join("pg_hba.conf"), &hba).unwrap();
            let log = dir.path().join("commands");
            std::fs::write(&log, "").unwrap();
            let output = std::process::Command::new("bash")
                .arg("-c")
                .arg(&script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("COMMAND_LOG", &log)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "monitor restart failed: {output:?}"
            );
            assert_eq!(
                std::fs::read_to_string(pgdata.join("pg_hba.conf")).unwrap(),
                hba
            );
            let calls = std::fs::read_to_string(log).unwrap();
            assert!(calls.contains("pg_autoctl run"));
            assert!(!calls.contains("config set"));
            assert!(
                !calls.contains("psql"),
                "restart must not change credentials independently"
            );
        }
    }

    /// The monitor URI a pre-SCRAM keeper has in its configuration.
    const LEGACY_MONITOR_URI: &str = "postgresql://autoctl_node@monitor-host:5432/pg_auto_failover";

    /// A `gosu` standing in for `gosu postgres pg_autoctl ...` on a member.
    ///
    /// `show file` answers from `$CONFIG_FILE`; `config get|set` persist into
    /// `$CONFIG_STORE.<key>` the way pg_autoctl's own file does; PostgreSQL
    /// is down, so every psql call fails. The first `$FLAKY_CONFIG_CALLS`
    /// `config` calls fail with the error pg_autoctl prints when it reads
    /// its configuration mid-rewrite, and the first `$STALE_SETS`
    /// `config set` calls store an older value, as the keeper's own copy
    /// overwrites a value written between its read and its write.
    const FAKE_GOSU: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$COMMAND_LOG"
case "$*" in
  "postgres sh -s -- "*) shift; exec "$@" ;;
  *"pg_autoctl show file"*) printf '%s\n' "$CONFIG_FILE" ;;
  *"pg_autoctl config "*)
    CALLS=$(cat "$CONFIG_STORE.calls" 2>/dev/null || echo 0)
    CALLS=$((CALLS + 1))
    echo "$CALLS" > "$CONFIG_STORE.calls"
    if [ "$CALLS" -le "${FLAKY_CONFIG_CALLS:-0}" ]; then
      echo "ERROR Failed to find section pg_autoctl in \"$CONFIG_FILE\"" >&2
      echo "ERROR Failed to parse configuration file \"$CONFIG_FILE\"" >&2
      exit 1
    fi
    # gosu postgres pg_autoctl config <verb> --pgdata <dir> <key> [value]
    case "$4" in
      set)
        STALE=$(cat "$CONFIG_STORE.stale" 2>/dev/null || echo 0)
        if [ "$STALE" -lt "${STALE_SETS:-0}" ]; then
          echo $((STALE + 1)) > "$CONFIG_STORE.stale"
          printf '%s' stale > "$CONFIG_STORE.$7"
        else
          printf '%s' "$8" > "$CONFIG_STORE.$7"
        fi
        printf '%s\n' "$8"
        ;;
      get)
        cat "$CONFIG_STORE.$7" 2>/dev/null || exit 1
        echo
        ;;
    esac
    ;;
  *psql*) exit 2 ;;
esac
exit 0
"#;

    struct NodePrepareRun {
        success: bool,
        stderr: String,
        replication_password: String,
        monitor_uri: String,
    }

    /// Runs the NodePrepare script against [`FAKE_GOSU`] on a standby with
    /// no database yet (so the script ends after the configuration steps).
    /// `None` when bash is unavailable.
    fn run_node_prepare(
        flaky_config_calls: u32,
        stale_sets: u32,
        config_file_exists: bool,
    ) -> Option<NodePrepareRun> {
        run_node_prepare_from(
            flaky_config_calls,
            stale_sets,
            config_file_exists,
            LEGACY_MONITOR_URI,
        )
    }

    /// [`run_node_prepare`] on a member whose configured monitor URI is
    /// `configured_monitor_uri`.
    fn run_node_prepare_from(
        flaky_config_calls: u32,
        stale_sets: u32,
        config_file_exists: bool,
        configured_monitor_uri: &str,
    ) -> Option<NodePrepareRun> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        // `sleep` is a no-op so the retry backoff does not slow the test.
        for command in ["chown", "chmod", "sleep"] {
            let path = bin.join(command);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let gosu = bin.join("gosu");
        std::fs::write(&gosu, FAKE_GOSU).unwrap();
        std::fs::set_permissions(gosu, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config_file = dir.path().join("xdg/pg_autoctl.cfg");
        std::fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        if config_file_exists {
            std::fs::write(&config_file, "[pg_autoctl]\n").unwrap();
        }
        let store = dir.path().join("config-store");
        std::fs::write(
            format!("{}.pg_autoctl.monitor", store.display()),
            configured_monitor_uri,
        )
        .unwrap();
        let pgdata = dir.path().join("pgdata");
        let script = PostgresClusterService::auth_upgrade_command(AuthUpgradeStep::NodePrepare)[2]
            .replace("/var/lib/postgresql/pgdata", pgdata.to_str().unwrap())
            .replace(
                "/var/lib/postgresql/.pgpass",
                dir.path().join(".pgpass").to_str().unwrap(),
            );
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("COMMAND_LOG", dir.path().join("commands"))
            .env("CONFIG_FILE", &config_file)
            .env("CONFIG_STORE", &store)
            .env("FLAKY_CONFIG_CALLS", flaky_config_calls.to_string())
            .env("STALE_SETS", stale_sets.to_string())
            .env("NODE_PORT", "6201")
            .env("AUTOCTL_NODE_PASSWORD", "node-secret")
            .env("REPLICATION_PASSWORD", "replication-secret")
            .output()
            .ok()?;
        let read = |key: &str| {
            std::fs::read_to_string(format!("{}.{key}", store.display())).unwrap_or_default()
        };
        Some(NodePrepareRun {
            success: output.status.success(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            replication_password: read("replication.password"),
            monitor_uri: read("pg_autoctl.monitor"),
        })
    }

    /// A running keeper rewrites its configuration file in place on every
    /// reload, and each `pg_autoctl config set` of the upgrade signals one.
    /// The next `config get|set` can therefore read a half-written file and
    /// fail ("Failed to find section pg_autoctl"). NodePrepare must retry
    /// rather than turn that into a failed upgrade step.
    #[test]
    fn node_prepare_retries_pg_autoctl_config_while_the_keeper_rewrites_it() {
        let Some(run) = run_node_prepare(7, 0, true) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(run.success, "NodePrepare failed: {}", run.stderr);
        assert_eq!(run.replication_password, "replication-secret");
        assert_eq!(
            run.monitor_uri, LEGACY_MONITOR_URI,
            "the monitor password is never put into the configured URI"
        );
        assert!(
            !run.stderr.contains("replication-secret") && !run.stderr.contains("node-secret"),
            "credentials must never be printed: {}",
            run.stderr
        );
    }

    /// The keeper may write back its older copy over a value just stored.
    /// NodePrepare reads every value back and stores it again.
    #[test]
    fn node_prepare_stores_again_a_value_the_keeper_overwrote() {
        let Some(run) = run_node_prepare_from(
            0,
            2,
            true,
            "postgresql://autoctl_node:node-secret@monitor-host:5432/pg_auto_failover",
        ) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(run.success, "NodePrepare failed: {}", run.stderr);
        assert_eq!(run.replication_password, "replication-secret");
        assert_eq!(run.monitor_uri, LEGACY_MONITOR_URI);
    }

    /// Regression for the `autoctl_node` password appearing in plain text in
    /// data members' logs: pg_autoctl prints its configured monitor URI when
    /// it cannot reach the monitor, and earlier versions injected the
    /// password into it. NodePrepare rewrites such a URI without the
    /// password (libpq reads it from .pgpass) and leaves the rest intact.
    #[test]
    fn node_prepare_removes_the_password_from_the_configured_monitor_uri() {
        for (configured, wanted) in [
            (
                "postgresql://autoctl_node:node-secret@monitor-host:5432/pg_auto_failover",
                LEGACY_MONITOR_URI,
            ),
            (
                "postgres://autoctl_node:old-secret@[fd00::10]:6030/pg_auto_failover?sslmode=require",
                "postgres://autoctl_node@[fd00::10]:6030/pg_auto_failover?sslmode=require",
            ),
            (LEGACY_MONITOR_URI, LEGACY_MONITOR_URI),
        ] {
            let Some(run) = run_node_prepare_from(0, 0, true, configured) else {
                eprintln!("bash unavailable; skipping");
                return;
            };
            assert!(run.success, "NodePrepare failed: {}", run.stderr);
            assert_eq!(run.monitor_uri, wanted, "from {configured}");
            assert!(
                !run.stderr.contains("secret"),
                "credentials must never be printed: {}",
                run.stderr
            );
        }
    }

    /// A keeper that overwrites the value every time must not keep the step
    /// looping: after five read-backs that disagree it stops, names the
    /// setting, and fails without printing either password.
    #[test]
    fn node_prepare_gives_up_when_the_keeper_keeps_overwriting_a_value() {
        let Some(run) = run_node_prepare(0, 1_000_000, true) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(!run.success, "repeated overwrites must fail the step");
        assert!(
            run.stderr
                .contains("pg_autoctl config replication.password was overwritten"),
            "names the setting and the cause: {}",
            run.stderr
        );
        assert!(
            run.stderr.contains("5 times in a row"),
            "reports the attempt limit: {}",
            run.stderr
        );
        assert!(
            !run.stderr.contains("replication-secret") && !run.stderr.contains("node-secret"),
            "credentials must never be printed: {}",
            run.stderr
        );
        assert_eq!(
            run.monitor_uri, LEGACY_MONITOR_URI,
            "no later setting may be touched once the step has failed"
        );
    }

    /// A step that cannot store the configuration must say which setting
    /// failed and why -- the control plane reports this output, and an empty
    /// string leaves nothing to act on -- without printing the password.
    #[test]
    fn node_prepare_reports_why_the_configuration_could_not_be_stored() {
        let Some(run) = run_node_prepare(1_000_000, 0, true) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(!run.success, "a permanent pg_autoctl failure must fail");
        assert!(
            run.stderr.contains("config set replication.password"),
            "names the setting: {}",
            run.stderr
        );
        assert!(
            run.stderr.contains("Failed to find section pg_autoctl"),
            "carries pg_autoctl's own message: {}",
            run.stderr
        );
        assert!(
            !run.stderr.contains("replication-secret"),
            "credentials must never be printed: {}",
            run.stderr
        );
    }

    /// A member whose pg_autoctl configuration does not exist is not
    /// initialized; the step must say so instead of exiting silently.
    #[test]
    fn node_prepare_explains_a_missing_pg_autoctl_configuration() {
        let Some(run) = run_node_prepare(0, 0, false) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(!run.success);
        assert!(
            run.stderr.contains("does not exist"),
            "explains the failure: {}",
            run.stderr
        );
    }

    /// Regression for #1352: adding a replica re-ran the in-place upgrade on
    /// an existing standby still waiting for its initial base backup. It has
    /// pg_autoctl configuration but no `$PGDATA` directory, so NodePrepare
    /// failed with "ln: failed to create symbolic link .../pg_autoctl.cfg".
    /// Both data-node steps must instead converge without creating `$PGDATA`
    /// (pg_autoctl moves the backup into place there) and without waiting for
    /// a server that cannot start until the backup completes.
    #[test]
    fn data_node_upgrade_steps_converge_on_a_standby_without_a_database() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for command in ["chown", "chmod"] {
            let path = bin.join(command);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config_file = dir.path().join("xdg/pg_autoctl.cfg");
        std::fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        std::fs::write(&config_file, "[pg_autoctl]\n").unwrap();
        // pg_autoctl answers from its configuration; PostgreSQL is not
        // running, so every psql call fails.
        let gosu = bin.join("gosu");
        std::fs::write(&gosu, FAKE_GOSU).unwrap();
        std::fs::set_permissions(gosu, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config_store = dir.path().join("config-store");
        std::fs::write(
            format!("{}.pg_autoctl.monitor", config_store.display()),
            LEGACY_MONITOR_URI,
        )
        .unwrap();

        let pgdata = dir.path().join("pgdata");
        let pgpass = dir.path().join(".pgpass");
        for step in [AuthUpgradeStep::NodePrepare, AuthUpgradeStep::NodeEnforce] {
            let log = dir.path().join("commands");
            std::fs::write(&log, "").unwrap();
            let script = PostgresClusterService::auth_upgrade_command(step)[2]
                .replace("/var/lib/postgresql/pgdata", pgdata.to_str().unwrap())
                .replace("/var/lib/postgresql/.pgpass", pgpass.to_str().unwrap());
            let Ok(mut child) = std::process::Command::new("bash")
                .arg("-c")
                .arg(&script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("COMMAND_LOG", &log)
                .env("CONFIG_FILE", &config_file)
                .env("CONFIG_STORE", &config_store)
                .env("NODE_PORT", "6201")
                .env("AUTOCTL_NODE_PASSWORD", "node-secret")
                .env("REPLICATION_PASSWORD", "replication-secret")
                .stderr(std::process::Stdio::piped())
                .spawn()
            else {
                eprintln!("bash unavailable; skipping {step:?} script test");
                return;
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    panic!(
                        "{step:?} waited for a server a standby without a database cannot start"
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            let mut stderr = String::new();
            std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr).unwrap();
            assert!(status.success(), "{step:?} failed: {stderr}");
            assert!(
                !pgdata.exists(),
                "{step:?} must not create PGDATA ahead of the base backup"
            );
            assert!(stderr.contains("no database yet"), "{step:?}: {stderr}");
            if step == AuthUpgradeStep::NodePrepare {
                // The standby still records the credentials it will use.
                let calls = std::fs::read_to_string(&log).unwrap();
                assert!(calls.contains("config set"), "{calls}");
                assert!(calls.contains("replication.password"), "{calls}");
                assert!(std::fs::read_to_string(&pgpass)
                    .unwrap()
                    .contains("pgautofailover_replicator:replication-secret"));
            }
        }
    }

    /// The no-database shortcut belongs to the exec'd upgrade only: in the
    /// entrypoint, the replicator-password loop must keep waiting for
    /// `pg_autoctl run` to start PostgreSQL on a freshly initialized primary.
    #[test]
    fn entrypoint_keeps_waiting_for_postgres_before_setting_the_replicator_password() {
        let service = PostgresClusterService::new("test".into());
        let entrypoint = &service.node_command()[2];
        assert!(!entrypoint.contains("TEMPS_AUTH_UPGRADE=1"));
        for step in [AuthUpgradeStep::NodePrepare, AuthUpgradeStep::NodeEnforce] {
            assert!(PostgresClusterService::auth_upgrade_command(step)[2]
                .contains("TEMPS_AUTH_UPGRADE=1"));
        }
    }

    /// Regression: after an unclean restart a member found its own stale
    /// pidfile ("already running with PID 1") and crash-looped, because the
    /// cleanup glob stopped two levels below where pg_autoctl writes it.
    #[test]
    fn stale_pidfile_cleanup_reaches_pg_autoctls_nested_pidfile() {
        let root = tempfile::tempdir().expect("temp dir");
        let runtime = root.path().join("pg_autoctl");
        let nested = runtime.join("var/lib/postgresql/monitor");
        std::fs::create_dir_all(&nested).expect("create pidfile dir");
        let pidfile = nested.join("pg_autoctl.pid");
        let unrelated = nested.join("pg_autoctl.state");
        std::fs::write(&pidfile, "1\n").expect("write pidfile");
        std::fs::write(&unrelated, "keep").expect("write state");

        let script =
            STALE_PIDFILE_CLEANUP.replace("/tmp/pg_autoctl", &runtime.display().to_string());
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run cleanup");

        assert!(status.success());
        assert!(!pidfile.exists(), "the nested pidfile must be removed");
        assert!(unrelated.exists(), "only pidfiles are removed");

        // A first boot has no runtime dir at all; that must not fail the
        // `set -e` monitor script.
        let missing = STALE_PIDFILE_CLEANUP.replace(
            "/tmp/pg_autoctl",
            &root.path().join("absent").display().to_string(),
        );
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("set -e\n{missing}"))
            .status()
            .expect("run cleanup");
        assert!(status.success());
    }

    #[test]
    fn member_commands_clear_stale_pidfiles_before_running() {
        let svc = PostgresClusterService::new("ha-pg".to_string());
        for script in [&svc.monitor_command()[2], &svc.node_command()[2]] {
            let cleanup = script
                .find(STALE_PIDFILE_CLEANUP)
                .expect("the start script must clear stale pidfiles");
            let run = script.find("pg_autoctl run").expect("runs pg_autoctl");
            assert!(
                cleanup < run,
                "cleanup must happen before pg_autoctl starts"
            );
            assert!(!script.contains("/tmp/pg_autoctl/*/*.pid"));
        }
    }

    #[test]
    fn standby_clones_request_a_fast_checkpoint_before_pg_autoctl_starts() {
        let script = offline_service().node_command()[2].clone();
        let wrapper = script
            .find(&rejoin_binary_wrappers_snippet(PG_BINDIR_GLOB, NODE_PGDATA))
            .expect("the data node script installs the fast-checkpoint wrapper");
        let create = script
            .find("pg_autoctl create postgres")
            .expect("create runs");
        let run = script.find("pg_autoctl run").expect("run runs");
        assert!(
            wrapper < create && wrapper < run,
            "the wrapper must be in place before pg_autoctl clones a standby"
        );
        // The monitor never clones, so it does not touch its binaries.
        assert!(!offline_service().monitor_command()[2].contains("pg_basebackup"));
    }

    /// Runs the real snippet against a stand-in `pg_basebackup` that records
    /// its arguments, twice (a container restart), and checks what pg_autoctl
    /// would actually execute.
    #[cfg(unix)]
    #[test]
    fn fast_checkpoint_wrapper_passes_the_flag_and_survives_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let bindir = root.path().join("18").join("bin");
        std::fs::create_dir_all(&bindir).unwrap();
        let recorded = root.path().join("args");
        let original = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n",
            recorded.display()
        );
        let pg_basebackup = bindir.join("pg_basebackup");
        std::fs::write(&pg_basebackup, &original).unwrap();
        std::fs::set_permissions(
            &pg_basebackup,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        let glob = format!("{}/*/bin", root.path().display());
        let snippet = rejoin_binary_wrappers_snippet(&glob, "/nonexistent/pgdata");
        for _ in 0..2 {
            let status = std::process::Command::new("bash")
                .arg("-c")
                .arg(format!("set -e\n{snippet}"))
                .status()
                .expect("run the snippet");
            assert!(status.success());
        }

        let real = bindir.join(format!("pg_basebackup{REAL_PG_BASEBACKUP_SUFFIX}"));
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            original,
            "the real binary is moved aside once and never overwritten"
        );
        let status = std::process::Command::new(&pg_basebackup)
            .args(["-w", "-d", "host=primary port=6121", "--wal-method=stream"])
            .status()
            .expect("run the wrapper");
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&recorded).unwrap().trim(),
            "--checkpoint=fast -w -d host=primary port=6121 --wal-method=stream"
        );
    }

    /// A stop between moving the real binary aside and installing the
    /// wrapper leaves only `pg_basebackup.temps-real`; the next start must
    /// put the wrapper back rather than skip the directory.
    #[cfg(unix)]
    #[test]
    fn fast_checkpoint_wrapper_is_repaired_after_an_interrupted_install() {
        let root = tempfile::tempdir().unwrap();
        let bindir = root.path().join("18").join("bin");
        std::fs::create_dir_all(&bindir).unwrap();
        let recorded = root.path().join("args");
        let real = bindir.join(format!("pg_basebackup{REAL_PG_BASEBACKUP_SUFFIX}"));
        std::fs::write(
            &real,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n",
                recorded.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&real, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let pg_basebackup = bindir.join("pg_basebackup");
        assert!(
            !pg_basebackup.exists(),
            "the interrupted state has no command"
        );

        let glob = format!("{}/*/bin", root.path().display());
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "set -e\n{}",
                rejoin_binary_wrappers_snippet(&glob, "/nonexistent/pgdata")
            ))
            .status()
            .expect("run the snippet");
        assert!(status.success());

        let status = std::process::Command::new(&pg_basebackup)
            .args(["-w", "-D", "/tmp/x"])
            .status()
            .expect("run the repaired wrapper");
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&recorded).unwrap().trim(),
            "--checkpoint=fast -w -D /tmp/x"
        );
    }

    /// A bin directory with stand-ins for `pg_basebackup` and `pg_rewind`
    /// (recording their arguments to `<name>.args`) and a `pg_ctl` whose
    /// `status` exits with the code in `pg_ctl.status`, wrapped by the real
    /// snippet for the data directory `pgdata`.
    #[cfg(unix)]
    fn wrapped_bindir(root: &std::path::Path, pgdata: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bindir = root.join("18").join("bin");
        std::fs::create_dir_all(&bindir).unwrap();
        for name in ["pg_basebackup", "pg_rewind"] {
            let path = bindir.join(name);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n",
                    root.join(format!("{name}.args")).display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }
        let pg_ctl = bindir.join("pg_ctl");
        std::fs::write(
            &pg_ctl,
            format!(
                "#!/bin/sh\nexit $(cat '{}')\n",
                root.join("pg_ctl.status").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pg_ctl, PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(root.join("pg_ctl.status"), "3").unwrap();
        let glob = format!("{}/*/bin", root.display());
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "set -e\n{}",
                rejoin_binary_wrappers_snippet(&glob, &pgdata.display().to_string())
            ))
            .status()
            .expect("run the snippet");
        assert!(status.success());
        bindir
    }

    #[cfg(unix)]
    fn run(bin: &std::path::Path, args: &[&str]) -> (bool, String) {
        let output = std::process::Command::new(bin)
            .args(args)
            .output()
            .expect("run the wrapper");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }

    /// F-ha-21: pg_autoctl removes the data directory once a full copy
    /// completes, and stops at the first entry it cannot remove, after
    /// deleting everything before it. The copy is refused before it starts
    /// when the directory could not be removed (here: its parent is not
    /// writable), so nothing is deleted; a directory that can be is copied
    /// with a fast checkpoint, and a clone straight into it is not checked.
    #[cfg(unix)]
    #[test]
    fn a_full_copy_is_refused_before_it_starts_when_the_data_directory_cannot_be_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("lib");
        let pgdata = parent.join("pgdata");
        std::fs::create_dir_all(pgdata.join("pg_wal")).unwrap();
        std::fs::write(pgdata.join("PG_VERSION"), "18\n").unwrap();
        let bindir = wrapped_bindir(root.path(), &pgdata);
        let pg_basebackup = bindir.join("pg_basebackup");
        let copy = root.path().join("backup").display().to_string();
        let recorded = root.path().join("pg_basebackup.args");

        let (ok, _) = run(&pg_basebackup, &["-w", "--pgdata", &copy]);
        assert!(ok);
        assert_eq!(
            std::fs::read_to_string(&recorded).unwrap().trim(),
            format!("--checkpoint=fast -w --pgdata {copy}")
        );
        std::fs::remove_file(&recorded).unwrap();

        std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o500)).unwrap();
        let refused = run(&pg_basebackup, &["-w", "--pgdata", &copy]);
        let cloned_in_place = run(&pg_basebackup, &["-w", "-D", &pgdata.display().to_string()]);
        std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o755)).unwrap();
        assert!(!refused.0, "the copy was not refused");
        assert!(
            refused.1.contains("refusing to let pg_autoctl replace"),
            "{}",
            refused.1
        );
        assert!(cloned_in_place.0, "{}", cloned_in_place.1);
        assert_eq!(
            std::fs::read_to_string(&recorded).unwrap().trim(),
            format!("--checkpoint=fast -w -D {}", pgdata.display()),
            "only the clone in place ran"
        );
        assert!(pgdata.join("PG_VERSION").exists());
    }

    /// pg_rewind runs only on a data directory PostgreSQL is stopped on
    /// (`pg_ctl status` exit 3). Running, or no longer a data directory
    /// (exit 4, what a half-removed one reports), it is refused, so
    /// pg_autoctl falls back to a full copy; a directory that could not be
    /// replaced is refused too, before pg_rewind rewrites anything.
    #[cfg(unix)]
    #[test]
    fn pg_rewind_runs_only_on_a_stopped_complete_replaceable_data_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("lib");
        let pgdata = parent.join("pgdata");
        std::fs::create_dir_all(&pgdata).unwrap();
        let bindir = wrapped_bindir(root.path(), &pgdata);
        let pg_rewind = bindir.join("pg_rewind");
        let target = pgdata.display().to_string();
        let args = [
            "--target-pgdata",
            target.as_str(),
            "--source-server",
            "host=p",
        ];
        let recorded = root.path().join("pg_rewind.args");
        let status_file = root.path().join("pg_ctl.status");

        for (status, expected) in [
            ("0", "PostgreSQL is not stopped"),
            ("4", "not a complete data directory"),
        ] {
            std::fs::write(&status_file, status).unwrap();
            let (ok, stderr) = run(&pg_rewind, &args);
            assert!(!ok, "pg_ctl status {status}: pg_rewind ran");
            assert!(stderr.contains(expected), "{status}: {stderr}");
            assert!(!recorded.exists(), "{status}: pg_rewind ran");
        }

        std::fs::write(&status_file, "3").unwrap();
        std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o500)).unwrap();
        let refused = run(&pg_rewind, &args);
        std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o755)).unwrap();
        assert!(!refused.0 && !recorded.exists(), "{}", refused.1);

        let (ok, stderr) = run(&pg_rewind, &args);
        assert!(ok, "{stderr}");
        assert_eq!(
            std::fs::read_to_string(&recorded).unwrap().trim(),
            format!("--target-pgdata {target} --source-server host=p")
        );
    }

    /// No PostgreSQL bin directory (another image layout): nothing to wrap,
    /// and the entrypoint must carry on.
    #[cfg(unix)]
    #[test]
    fn fast_checkpoint_snippet_is_a_no_op_without_postgres_binaries() {
        let root = tempfile::tempdir().unwrap();
        let glob = format!("{}/*/bin", root.path().display());
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "set -e\n{}",
                rejoin_binary_wrappers_snippet(&glob, "/nonexistent/pgdata")
            ))
            .status()
            .expect("run the snippet");
        assert!(status.success());
    }

    #[test]
    fn test_monitor_command_contains_ssl() {
        let service = PostgresClusterService::new("test".to_string());
        let cmd = service.monitor_command();
        let script = &cmd[2];
        assert!(script.contains("gosu postgres pg_autoctl create monitor"));
        assert!(script.contains("--ssl-self-signed"));
        assert!(script.contains("--pgport \"$MONITOR_PORT\""));
        assert!(script.contains("gosu postgres pg_autoctl run"));
        assert!(script.contains("$MONITOR_HOSTNAME"));
        assert!(script.contains("chown -R postgres:postgres"));
        // autoctl_node (node registration) authenticates with SCRAM, never trust
        assert!(script.contains("--auth scram-sha-256"));
        assert!(script.contains("hostssl pg_auto_failover autoctl_node 0.0.0.0/0 scram-sha-256"));
        assert!(script.contains("ALTER ROLE autoctl_node PASSWORD :'pw'"));
        assert!(script.contains("$AUTOCTL_NODE_PASSWORD"));
        assert_no_trust_for_infrastructure_roles(script);
    }

    #[test]
    fn test_node_command_contains_monitor_uri() {
        let service = PostgresClusterService::new("test".to_string());
        let cmd = service.node_command();
        let script = &cmd[2];
        assert!(script.contains("gosu postgres pg_autoctl create postgres"));
        assert!(script.contains("--pgport \"$NODE_PORT\""));
        assert!(script.contains("$MONITOR_URI"));
        assert!(script.contains("$NODE_HOSTNAME"));
        assert!(script.contains("--ssl-self-signed"));
        assert!(script.contains("chown -R postgres:postgres"));
        assert!(script.contains("--auth scram-sha-256"));
        assert!(script.contains("replication pgautofailover_replicator 0.0.0.0/0 scram-sha-256"));
        // .pgpass is written before `create` clones a standby from the primary
        let pgpass = script.find(".pgpass").expect("pgpass written");
        let create = script
            .find("pg_autoctl create postgres")
            .expect("create runs");
        assert!(
            pgpass < create,
            "pgpass must exist before the standby clone"
        );
        assert!(script.contains("ALTER ROLE pgautofailover_replicator PASSWORD :'pw'"));
        assert_no_trust_for_infrastructure_roles(script);
    }

    /// Service whose command generators never contact Docker.
    fn offline_service() -> PostgresClusterService {
        PostgresClusterService::new("test".into())
    }

    /// The `pg_hba` lines a script appends for the application catch-all.
    fn app_catch_all_rules(script: &str) -> Vec<String> {
        script
            .lines()
            .filter(|l| l.contains("echo '") && l.contains(" all all "))
            .map(|l| l.trim().to_string())
            .collect()
    }

    #[test]
    fn node_command_app_catch_all_uses_scram_not_md5() {
        let script = offline_service().node_command()[2].clone();
        let rules = app_catch_all_rules(&script);
        assert_eq!(
            rules,
            [
                "echo 'hostssl all all 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "echo 'hostssl all all ::/0 scram-sha-256' >> \"$HBA\"",
                "echo 'host all all 0.0.0.0/0 scram-sha-256' >> \"$HBA\"",
                "echo 'host all all ::/0 scram-sha-256' >> \"$HBA\"",
            ]
        );
        // An existing catch-all of either method (a legacy md5 volume, or
        // a pg_hba.conf cloned from the primary) is not duplicated.
        assert!(script
            .contains("grep -Eq '^host all all 0\\.0\\.0\\.0/0 (md5|scram-sha-256)' \"$HBA\""));
        // Linked apps receive a POSTGRES_URL without `sslmode`, so non-TLS
        // application connections must keep working.
        assert!(!script.contains("hostnossl all all"), "{script}");
    }

    #[test]
    fn node_command_decides_app_auth_after_infrastructure_rewrite() {
        let script = offline_service().node_command()[2].clone();
        let enforce = script
            .find(NODE_ENFORCE_SNIPPET)
            .expect("infrastructure enforce runs");
        let app_auth = script
            .find(NODE_APP_AUTH_SNIPPET)
            .expect("application auth decision runs");
        assert!(
            enforce < app_auth,
            "both rewrite pg_hba.conf; they must not run concurrently"
        );
        assert!(app_auth < script.find("exec gosu postgres pg_autoctl run").unwrap());
        // The decision is based on stored hashes, never on assumptions.
        assert!(NODE_APP_AUTH_SNIPPET
            .contains("FROM pg_authid WHERE rolcanlogin AND rolpassword LIKE 'md5%'"));
    }

    #[test]
    fn auth_upgrade_node_enforce_applies_app_auth_decision_and_waits() {
        let node =
            PostgresClusterService::auth_upgrade_command(AuthUpgradeStep::NodeEnforce)[2].clone();
        let enforce = node.find(NODE_ENFORCE_SNIPPET).expect("enforce body");
        let app_auth = node.find(NODE_APP_AUTH_SNIPPET).expect("app auth decision");
        assert!(enforce < app_auth);
        assert!(node.trim_end().ends_with("wait $!"), "{node}");
        for step in [
            AuthUpgradeStep::MonitorPrepare,
            AuthUpgradeStep::NodePrepare,
            AuthUpgradeStep::MonitorEnforce,
        ] {
            let script = PostgresClusterService::auth_upgrade_command(step)[2].clone();
            assert!(
                !script.contains("rolpassword LIKE 'md5%'"),
                "{step:?} must not touch application auth"
            );
        }
    }

    /// Run [`NODE_APP_AUTH_SNIPPET`] against a temporary `pg_hba.conf`
    /// with `gosu` stubbed: `psql` reports `md5_roles`, `pg_ctl` is
    /// recorded. Returns `(pg_hba.conf, stderr, reloaded)`, or `None` when
    /// bash is unavailable.
    #[cfg(unix)]
    fn run_app_auth_snippet(hba: &str, md5_roles: &str) -> Option<(String, String, bool)> {
        let (hba, stderr, reloaded, succeeded) = run_app_auth_snippet_status(hba, md5_roles)?;
        assert!(succeeded, "snippet failed: {stderr}");
        Some((hba, stderr, reloaded))
    }

    /// Like [`run_app_auth_snippet`], also returning whether the job exited
    /// 0. `sleep` is stubbed so a PostgreSQL that never answers exhausts the
    /// retry loop immediately.
    #[cfg(unix)]
    fn run_app_auth_snippet_status(
        hba: &str,
        md5_roles: &str,
    ) -> Option<(String, String, bool, bool)> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        for (command, body) in [
            (
                "gosu",
                "[ \"$1\" = postgres ] || exit 1\nshift\nexec \"$@\"",
            ),
            ("psql", "printf '%s\\n' \"$MD5_ROLES_STUB\""),
            ("pg_ctl", "printf 'reload\\n' >> \"$COMMAND_LOG\""),
            (
                "flock",
                "[ \"$*\" = '-w 15 9' ] && [ -f \"$COMMAND_LOG.lock\" ]",
            ),
            ("sleep", "exit 0"),
        ] {
            let path = bin.join(command);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let pgdata = dir.path().join("pgdata");
        std::fs::create_dir(&pgdata).unwrap();
        std::fs::write(pgdata.join("pg_hba.conf"), hba).unwrap();
        let log = dir.path().join("commands");
        std::fs::write(&log, "").unwrap();
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "{}\nwait $!",
                NODE_APP_AUTH_SNIPPET.replace("/tmp/temps-fence.lock", "$COMMAND_LOG.lock")
            ))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("PGDATA", &pgdata)
            .env("NODE_PORT", "5432")
            .env("MD5_ROLES_STUB", md5_roles)
            .env("COMMAND_LOG", &log)
            .output()
            .ok()?;
        let leftovers: Vec<_> = std::fs::read_dir(&pgdata)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "pg_hba.conf")
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
        Some((
            std::fs::read_to_string(pgdata.join("pg_hba.conf")).unwrap(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            std::fs::read_to_string(&log).unwrap().contains("reload"),
            output.status.success(),
        ))
    }

    #[cfg(unix)]
    #[test]
    fn app_auth_fails_when_postgres_never_answers_so_the_upgrade_is_retried() {
        // `psql` prints nothing on every attempt, as when the server is down.
        let Some((hba, stderr, reloaded, succeeded)) =
            run_app_auth_snippet_status(LEGACY_NODE_HBA, "")
        else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(
            !succeeded,
            "an undecided member must fail the step, or the cluster is marked converged: {stderr}"
        );
        assert_eq!(hba, LEGACY_NODE_HBA, "rules must be left unchanged");
        assert!(!reloaded);
        assert!(
            stderr.contains("did not accept local connections") && stderr.contains("5432"),
            "{stderr}"
        );
    }

    const LEGACY_NODE_HBA: &str = "\
local   all             all                                     trust
hostnossl all pgautofailover_replicator 0.0.0.0/0 reject # Temps infrastructure authentication
hostssl all pgautofailover_replicator 0.0.0.0/0 scram-sha-256 # Temps infrastructure authentication
hostssl all all 0.0.0.0/0 md5
hostssl all all ::/0 md5
host all all 0.0.0.0/0 md5
host all all ::/0 md5
hostssl all \"pgautofailover_monitor\" 172.26.0.2/32 trust # Auto-generated by pg_auto_failover
host app_db app_user 10.0.0.0/8 md5
";

    #[cfg(unix)]
    #[test]
    fn app_auth_switches_catch_all_to_scram_when_no_md5_hashes_exist() {
        let Some((hba, stderr, reloaded)) = run_app_auth_snippet(LEGACY_NODE_HBA, "0") else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        let expected = LEGACY_NODE_HBA
            .replace("all all 0.0.0.0/0 md5", "all all 0.0.0.0/0 scram-sha-256")
            .replace("all all ::/0 md5", "all all ::/0 scram-sha-256");
        // Only the four catch-all lines change: initdb's local trust, the
        // infrastructure guards, pg_auto_failover's monitor rule and a
        // narrower operator rule are untouched.
        assert_eq!(hba, expected, "stderr: {stderr}");
        assert!(hba.contains("host app_db app_user 10.0.0.0/8 md5"));
        assert!(reloaded);
        assert!(stderr.contains("now use scram-sha-256"), "{stderr}");

        // Converged: a second run changes nothing and does not reload.
        let (again, _, reloaded) = run_app_auth_snippet(&expected, "0").unwrap();
        assert_eq!(again, expected);
        assert!(!reloaded);
    }

    #[cfg(unix)]
    #[test]
    fn app_auth_keeps_md5_and_explains_when_md5_hashes_exist() {
        let Some((hba, stderr, reloaded)) = run_app_auth_snippet(LEGACY_NODE_HBA, "2") else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert_eq!(hba, LEGACY_NODE_HBA);
        assert!(!reloaded);
        assert!(
            stderr.contains("keeping md5")
                && stderr.contains("2 login role(s) store an MD5 password hash"),
            "{stderr}"
        );

        // A SCRAM catch-all (new member cloned from a primary that still has
        // MD5-hashed roles) is put back to md5 so those roles can log in.
        let scram =
            LEGACY_NODE_HBA.replace("all all 0.0.0.0/0 md5", "all all 0.0.0.0/0 scram-sha-256");
        let (restored, _, reloaded) = run_app_auth_snippet(&scram, "1").unwrap();
        assert_eq!(restored, LEGACY_NODE_HBA);
        assert!(reloaded);
    }

    /// The app-user SQL heredoc is quoted: nothing in it is expanded by
    /// the shell, and the credentials only reach psql as variables.
    #[test]
    fn node_app_user_sql_never_splices_credentials() {
        let script = offline_service().node_command()[2].clone();
        assert!(script.contains("cat > \"$SQL_FILE\" <<'SQL_EOF'"));
        assert!(!script.contains("<<SQL_EOF"));
        for spliced in ["${POSTGRES_PASSWORD}", "${POSTGRES_USER}", "${POSTGRES_DB}"] {
            assert!(!script.contains(spliced), "{spliced} spliced into SQL");
        }
        assert!(script.contains("-v app_user=\"$POSTGRES_USER\" -v app_db=\"$POSTGRES_DB\""));
        // The password never reaches psql's argv (world-readable through
        // /proc/<pid>/cmdline): psql reads it from its own environment.
        assert!(
            !script.contains("app_password="),
            "password passed as an argument"
        );
        assert!(APP_USER_SQL.starts_with("\\set app_password `printenv POSTGRES_PASSWORD`\n"));
        // Values are quoted by psql and format(), never by hand.
        assert!(APP_USER_SQL.contains(
            "format('ALTER ROLE %I WITH LOGIN SUPERUSER PASSWORD %L', :'app_user', :'app_password')"
        ));
        assert!(
            APP_USER_SQL.contains("format('CREATE DATABASE %I OWNER %I', :'app_db', :'app_user')")
        );
        // Nothing that carries the password reaches the server log or
        // pg_stat_statements: the session silences them first.
        let first_password_use = APP_USER_SQL.find(":'app_password'").unwrap();
        for control in [
            "SET log_statement = 'none';",
            "SET log_min_duration_statement = -1;",
            "SET log_min_error_statement = 'panic';",
            "SET pg_stat_statements.track_utility = off;",
        ] {
            let at = APP_USER_SQL
                .find(control)
                .unwrap_or_else(|| panic!("{control} missing"));
            assert!(at < first_password_use, "{control} comes too late");
        }
        // The stored password is a SCRAM verifier whatever the server default.
        let pin = APP_USER_SQL
            .find("SET password_encryption = 'scram-sha-256';")
            .expect("password_encryption pinned");
        assert!(pin < APP_USER_SQL.find("PASSWORD %L").unwrap());
        // psql variables are not interpolated inside dollar-quoted bodies,
        // so the statement must not be wrapped in a DO block.
        assert!(!APP_USER_SQL.contains("$$"));
    }

    /// Run the generated heredoc with hostile credentials in the
    /// environment: the SQL file must be byte-for-byte [`APP_USER_SQL`].
    #[test]
    fn node_app_user_heredoc_is_not_expanded_by_the_shell() {
        let script = offline_service().node_command()[2].clone();
        let start = script
            .find("  cat > \"$SQL_FILE\" <<'SQL_EOF'")
            .expect("heredoc present");
        let end = script[start..]
            .find("\nSQL_EOF")
            .expect("heredoc terminated")
            + start;
        let heredoc = format!("{}\nSQL_EOF\ncat \"$SQL_FILE\"", &script[start..end]);
        let marker = std::env::temp_dir().join(format!("temps-heredoc-{}", uuid::Uuid::new_v4()));
        let Ok(output) = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "SQL_FILE=$(mktemp)\n{heredoc}\nrm -f \"$SQL_FILE\""
            ))
            .env("POSTGRES_USER", "app\"user")
            .env(
                "POSTGRES_PASSWORD",
                format!(
                    "pa'ss$(touch {m})`touch {m}`\\'; DROP ROLE x; --",
                    m = marker.display()
                ),
            )
            .env("POSTGRES_DB", "db'name")
            .output()
        else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim_end(),
            APP_USER_SQL
        );
        assert!(!marker.exists(), "password was executed by the shell");
    }

    #[test]
    fn standby_skips_app_user_alter() {
        let script = offline_service().node_command()[2].clone();
        let probe = script
            .find("-c 'SELECT pg_is_in_recovery()'")
            .expect("recovery probe");
        let alter = script.find("-f \"$SQL_FILE\"").expect("SQL applied");
        assert!(probe < alter);
        assert!(script.contains("    t) return 3 ;;"));
    }

    /// `APP_USER_SQL` and the SQL in [`NODE_APP_USER_APPLY_FN`] come from
    /// the same macro; this pins that the function really embeds it.
    #[test]
    fn app_user_apply_fn_embeds_app_user_sql() {
        assert!(NODE_APP_USER_APPLY_FN.contains(&format!(
            "<<'SQL_EOF' || {{ rm -f \"$SQL_FILE\"; return 5; }}\n{APP_USER_SQL}\nSQL_EOF"
        )));
        assert_eq!(SUPERUSER_APPLY_STANDBY_EXIT, 3);
        assert_eq!(SUPERUSER_APPLY_UNREACHABLE_EXIT, 4);
        assert_eq!(SUPERUSER_APPLY_FAILED_EXIT, 5);
        assert!(NODE_APP_USER_APPLY_FN.contains("*) return 4 ;;"));
        assert!(NODE_APP_USER_APPLY_FN.contains("|| STATUS=5"));
    }

    /// Password used by the app-user script tests; must never be printed.
    const APP_USER_TEST_PASSWORD: &str = "app-Secret-7c1e";

    /// Fake `gosu`: `psql -c 'SELECT pg_is_in_recovery()'` fails (server not
    /// up) for the first `$DOWN_PROBES` calls, answers `t` (standby) for the
    /// next `$STANDBY_PROBES`, then `f`; `psql -f` records the application
    /// and the password it was handed, and fails when `$APPLY_FAILS` is set.
    #[cfg(unix)]
    const FAKE_APP_USER_GOSU: &str = r#"#!/bin/bash
shift 2
case " $* " in
  *pg_is_in_recovery*)
    n=$(cat "$STATE/probes" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "$STATE/probes"
    if [ "$n" -le "$DOWN_PROBES" ]; then
      echo "psql: error: connection to server on socket failed" >&2
      exit 2
    fi
    if [ "$n" -le $((DOWN_PROBES + STANDBY_PROBES)) ]; then echo t; else echo f; fi
    ;;
  *" -f "*)
    printf '%s' "$PGOPTIONS" > "$STATE/pgoptions"
    printf '%s\n' "$@" > "$STATE/argv"
    while [ $# -gt 0 ]; do
      case "$1" in
        -f)
          grep -q "ALTER ROLE %I WITH LOGIN SUPERUSER PASSWORD %L" "$2" || exit 9
          # What psql's `\set app_password `printenv ...`` resolves to.
          if grep -qxF '\set app_password `printenv POSTGRES_PASSWORD`' "$2"; then
            printenv POSTGRES_PASSWORD | tr -d '\n' > "$STATE/password"
          fi
          ;;
      esac
      shift
    done
    if [ -n "$APPLY_FAILS" ]; then
      echo "ERROR: ALTER ROLE app PASSWORD '$POSTGRES_PASSWORD'" >&2
      exit 3
    fi
    echo applied >> "$STATE/applied"
    ;;
esac
exit 0
"#;

    #[cfg(unix)]
    struct AppUserRun {
        status: Option<i32>,
        stdout: String,
        stderr: String,
        probes: u32,
        applied: u32,
        password_seen: String,
        pgoptions: String,
        psql_argv: String,
    }

    /// A script run that has not finished by now never will (a regression
    /// that never applies, with `sleep` stubbed, spins). Generous: each
    /// attempt spawns a handful of processes, and on a heavily loaded host
    /// one spawn can take 100 ms, so the slow-start test can take ~40 s.
    #[cfg(unix)]
    const APP_USER_SCRIPT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

    /// Run `script` with [`FAKE_APP_USER_GOSU`], `sleep` stubbed and
    /// `mktemp` confined to a scratch directory (which must be empty again
    /// afterwards). `None` when bash is unavailable.
    #[cfg(unix)]
    fn run_app_user_script(
        script: &str,
        down_probes: u32,
        standby_probes: u32,
        apply_fails: bool,
    ) -> Option<AppUserRun> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let state = dir.path().join("state");
        let scratch = dir.path().join("tmp");
        for d in [&bin, &state, &scratch] {
            std::fs::create_dir(d).unwrap();
        }
        let write_exec = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exec("gosu", FAKE_APP_USER_GOSU);
        write_exec("sleep", "#!/bin/sh\nexit 0\n");
        write_exec(
            "mktemp",
            &format!(
                "#!/bin/sh\nexec /usr/bin/mktemp \"{}/app-user.XXXXXX\"\n",
                scratch.display()
            ),
        );
        use std::os::unix::process::CommandExt;
        let stdout_path = dir.path().join("stdout");
        let stderr_path = dir.path().join("stderr");
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(script)
            // Own process group, so a run that overstays its deadline can
            // be killed with its background loop.
            .process_group(0)
            .stdout(std::fs::File::create(&stdout_path).unwrap())
            .stderr(std::fs::File::create(&stderr_path).unwrap())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("STATE", &state)
            .env("DOWN_PROBES", down_probes.to_string())
            .env("STANDBY_PROBES", standby_probes.to_string())
            .env("APPLY_FAILS", if apply_fails { "1" } else { "" })
            .env("NODE_PORT", "5432")
            .env("POSTGRES_USER", "app")
            .env("POSTGRES_PASSWORD", APP_USER_TEST_PASSWORD)
            .env("POSTGRES_DB", "appdb")
            .spawn()
            .ok()?;
        let deadline = std::time::Instant::now() + APP_USER_SCRIPT_DEADLINE;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .status();
                let _ = child.wait();
                panic!(
                    "app-user script still running after {}s; stderr:\n{}",
                    APP_USER_SCRIPT_DEADLINE.as_secs(),
                    std::fs::read_to_string(&stderr_path).unwrap_or_default()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let leftovers: Vec<_> = std::fs::read_dir(&scratch).unwrap().collect();
        assert!(leftovers.is_empty(), "SQL file left behind: {leftovers:?}");
        let read = |name: &str| std::fs::read_to_string(state.join(name)).unwrap_or_default();
        Some(AppUserRun {
            status: status.code(),
            stdout: std::fs::read_to_string(&stdout_path).unwrap_or_default(),
            stderr: std::fs::read_to_string(&stderr_path).unwrap_or_default(),
            probes: read("probes").trim().parse().unwrap_or(0),
            applied: read("applied").lines().count() as u32,
            password_seen: read("password"),
            pgoptions: read("pgoptions"),
            psql_argv: read("argv"),
        })
    }

    /// The entrypoint's app-user loop, run in the foreground to completion.
    #[cfg(unix)]
    fn entrypoint_app_user_loop() -> String {
        format!("{NODE_APP_USER_APPLY_FN}\n{NODE_APP_USER_LOOP}\nwait $!")
    }

    /// Regression: the loop gave up after 60 attempts (about two minutes)
    /// and a primary whose PostgreSQL came up later never got the password.
    /// It must keep going past that window and apply it once it can.
    #[cfg(unix)]
    #[test]
    fn app_user_loop_keeps_retrying_past_a_slow_start_until_it_applies() {
        let Some(run) = run_app_user_script(&entrypoint_app_user_loop(), 75, 0, false) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert_eq!(run.status, Some(0), "stderr: {}", run.stderr);
        assert_eq!(
            run.probes, 76,
            "one probe per attempt until PostgreSQL answered"
        );
        assert_eq!(run.applied, 1, "applied exactly once");
        assert_eq!(run.password_seen, APP_USER_TEST_PASSWORD);
        assert!(
            run.stderr
                .contains("cannot set the password of the managed superuser yet")
                && run.stderr.contains("attempt 71"),
            "progress is reported periodically: {}",
            run.stderr
        );
        assert!(run
            .stderr
            .contains("set the password of the managed superuser on this primary (attempt 76)"));
        assert!(!run.stderr.contains(APP_USER_TEST_PASSWORD));
        assert!(!run.stdout.contains(APP_USER_TEST_PASSWORD));
    }

    /// A standby does not stop watching: if it is promoted before the
    /// password reached it (or it was never set on the old primary), it
    /// sets it itself as soon as it is the primary.
    #[cfg(unix)]
    #[test]
    fn app_user_loop_on_a_standby_applies_the_password_once_promoted() {
        let Some(run) = run_app_user_script(&entrypoint_app_user_loop(), 3, 40, false) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert_eq!(run.status, Some(0), "stderr: {}", run.stderr);
        assert_eq!(run.applied, 1);
        assert_eq!(run.probes, 44);
        assert_eq!(
            run.stderr.matches("this member is a standby").count(),
            1,
            "standby reported once: {}",
            run.stderr
        );
    }

    /// The repair the control plane execs: applies once on a primary,
    /// refuses on a standby or a server that is down, with a distinct exit
    /// status and a reason, and never prints the password, even when psql's
    /// own error output would contain it.
    #[cfg(unix)]
    #[test]
    fn superuser_repair_command_applies_once_and_explains_refusals() {
        let script = PostgresClusterService::superuser_repair_command()[2].clone();
        let Some(primary) = run_app_user_script(&script, 0, 0, false) else {
            eprintln!("bash unavailable; skipping");
            return;
        };
        assert_eq!(primary.status, Some(0), "stderr: {}", primary.stderr);
        assert_eq!((primary.probes, primary.applied), (1, 1));
        assert_eq!(primary.password_seen, APP_USER_TEST_PASSWORD);
        // Bounded: a lock on pg_authid cannot stall the repair forever.
        assert!(
            primary.pgoptions.contains("lock_timeout=10s")
                && primary.pgoptions.contains("statement_timeout=30s"),
            "{}",
            primary.pgoptions
        );

        let standby = run_app_user_script(&script, 0, 5, false).unwrap();
        assert_eq!(standby.status, Some(SUPERUSER_APPLY_STANDBY_EXIT as i32));
        assert_eq!(standby.applied, 0);
        assert!(standby.stderr.contains("standby"), "{}", standby.stderr);

        let down = run_app_user_script(&script, 5, 0, false).unwrap();
        assert_eq!(down.status, Some(SUPERUSER_APPLY_UNREACHABLE_EXIT as i32));
        assert!(
            down.stderr.contains("not accepting local connections"),
            "{}",
            down.stderr
        );

        let refused = run_app_user_script(&script, 0, 0, true).unwrap();
        assert_eq!(refused.status, Some(SUPERUSER_APPLY_FAILED_EXIT as i32));
        assert!(
            refused.stderr.contains("refused the statements"),
            "{}",
            refused.stderr
        );

        // psql got the password from its environment, not its arguments.
        assert!(
            primary.psql_argv.contains("app_user=app"),
            "{}",
            primary.psql_argv
        );
        assert!(
            !primary.psql_argv.contains(APP_USER_TEST_PASSWORD),
            "{}",
            primary.psql_argv
        );
        for run in [&primary, &standby, &down, &refused] {
            assert!(
                !run.stderr.contains(APP_USER_TEST_PASSWORD),
                "{}",
                run.stderr
            );
            assert!(
                !run.stdout.contains(APP_USER_TEST_PASSWORD),
                "{}",
                run.stdout
            );
        }
        // The password travels in the exec environment, never the command.
        assert!(!script.contains(APP_USER_TEST_PASSWORD));
        let env =
            PostgresClusterService::superuser_repair_env("app", APP_USER_TEST_PASSWORD, "appdb");
        assert_eq!(env["POSTGRES_PASSWORD"], APP_USER_TEST_PASSWORD);
        assert_eq!(env["POSTGRES_USER"], "app");
        assert_eq!(env["POSTGRES_DB"], "appdb");
    }

    #[test]
    fn test_build_member_params_monitor() {
        let service = PostgresClusterService::new("my-db".to_string());
        let config = PostgresClusterConfig {
            database: "postgres".to_string(),
            username: "postgres".to_string(),
            password: Some("pass".to_string()),
            max_connections: 100,
            replicas: 1,
            docker_image: None,
            ssl_mode: "prefer".to_string(),
        };

        let spec = ClusterMemberSpec {
            role: "monitor".to_string(),
            node_id: Some(1),
            ordinal: 0,
            hostname: Some("10.100.0.1".to_string()),
        };

        let params = service.build_member_params(
            &spec,
            &config,
            "10.100.0.1",
            6100,
            6100,
            crate::externalsvc::ServiceResourceLimits::default(),
            &test_auth(),
        );
        assert_eq!(params.container_name, "postgres-my-db-monitor");
        assert_eq!(params.container_port, 6100);
        assert_eq!(params.image, DEFAULT_CLUSTER_IMAGE);
        // Monitor env should contain the hostname and port for pg_autoctl advertisement
        assert_eq!(
            params.environment.get("MONITOR_HOSTNAME").unwrap(),
            "10.100.0.1"
        );
        assert_eq!(params.environment.get("MONITOR_PORT").unwrap(), "6100");
        assert_eq!(
            params.environment.get("AUTOCTL_NODE_PASSWORD"),
            Some(&test_auth().autoctl_node_password)
        );
        assert!(
            !params.environment.contains_key("REPLICATION_PASSWORD"),
            "the monitor never needs the replication secret"
        );
    }

    #[test]
    fn uri_host_brackets_only_ipv6_literals() {
        assert_eq!(uri_host("fd00::10"), "[fd00::10]");
        assert_eq!(uri_host("::1"), "[::1]");
        assert_eq!(uri_host("10.52.0.10"), "10.52.0.10");
        assert_eq!(uri_host("postgres-ha-pg-monitor"), "postgres-ha-pg-monitor");
        assert_eq!(
            uri_host("ha-pg-1.ha-pg.temps.local"),
            "ha-pg-1.ha-pg.temps.local"
        );
        // Already bracketed is not a bare literal: left alone, not doubled.
        assert_eq!(uri_host("[fd00::10]"), "[fd00::10]");
    }

    /// Regression: a control plane whose private address is IPv6 put it
    /// bare into the data members' monitor URI
    /// (`...@fd00::10:6030/pg_auto_failover`), which libpq cannot parse, so
    /// worker data members could never register.
    #[test]
    fn ipv6_monitor_address_yields_a_parseable_monitor_uri() {
        use std::str::FromStr;

        let service = PostgresClusterService::new("ha-pg".to_string());
        let config: PostgresClusterConfig =
            serde_json::from_value(serde_json::json!({ "password": "secret" })).unwrap();
        let spec = ClusterMemberSpec {
            role: "replica".to_string(),
            node_id: Some(2),
            ordinal: 1,
            hostname: Some("fd00::21".to_string()),
        };

        let params = service.build_member_params(
            &spec,
            &config,
            "fd00::10",
            6030,
            6031,
            crate::externalsvc::ServiceResourceLimits::default(),
            &test_auth(),
        );

        let uri = params.environment.get("MONITOR_URI").unwrap();
        assert!(uri.contains("@[fd00::10]:6030/pg_auto_failover"), "{uri}");
        let parsed = tokio_postgres::Config::from_str(uri).expect("monitor URI must parse");
        assert_eq!(
            parsed.get_hosts(),
            &[tokio_postgres::config::Host::Tcp("fd00::10".to_string())]
        );
        assert_eq!(parsed.get_ports(), &[6030]);
        // pg_autoctl's `--hostname` takes the bare address.
        assert_eq!(params.environment.get("NODE_HOSTNAME").unwrap(), "fd00::21");
    }

    #[test]
    fn ipv6_members_yield_a_parseable_cluster_connection_string() {
        use std::str::FromStr;

        let service = PostgresClusterService::new("ha-pg".to_string());
        let member = |hostname: &str, port: i32| ClusterMemberInfo {
            role: "replica".to_string(),
            hostname: hostname.to_string(),
            port,
            status: "running".to_string(),
        };
        let config = ServiceConfig {
            name: "ha-pg".to_string(),
            service_type: ServiceType::Postgres,
            version: None,
            parameters: serde_json::json!({ "password": "secret" }),
        };

        let url = service
            .cluster_connection_string(
                &[member("fd00::21", 6031), member("10.52.0.22", 6032)],
                &config,
            )
            .unwrap();

        assert!(url.contains("@[fd00::21]:6031,10.52.0.22:6032/"), "{url}");
        let parsed = tokio_postgres::Config::from_str(&url).expect("cluster URL must parse");
        assert_eq!(
            parsed.get_hosts(),
            &[
                tokio_postgres::config::Host::Tcp("fd00::21".to_string()),
                tokio_postgres::config::Host::Tcp("10.52.0.22".to_string()),
            ]
        );
        assert_eq!(parsed.get_ports(), &[6031, 6032]);
    }

    #[test]
    fn test_build_member_params_data_node() {
        let service = PostgresClusterService::new("my-db".to_string());
        let config = PostgresClusterConfig {
            database: "myapp".to_string(),
            username: "admin".to_string(),
            password: Some("secret".to_string()),
            max_connections: 200,
            replicas: 1,
            docker_image: None,
            ssl_mode: "prefer".to_string(),
        };

        let spec = ClusterMemberSpec {
            role: "primary".to_string(),
            node_id: Some(2),
            ordinal: 1,
            hostname: Some("10.100.0.2".to_string()),
        };

        let params = service.build_member_params(
            &spec,
            &config,
            "10.100.0.1",
            6100,
            6101,
            crate::externalsvc::ServiceResourceLimits::default(),
            &test_auth(),
        );
        assert_eq!(params.container_name, "postgres-my-db-1");
        assert_eq!(params.container_port, 6101);
        assert_eq!(
            params.environment.get("MONITOR_URI").unwrap(),
            "postgresql://autoctl_node@10.100.0.1:6100/pg_auto_failover"
        );
        // pg_autoctl logs the monitor URI verbatim when it cannot reach the
        // monitor, and the environment is visible to `docker inspect`: the
        // `autoctl_node` password goes only to the .pgpass it writes.
        assert!(
            params
                .environment
                .iter()
                .filter(|(key, _)| key.as_str() != "AUTOCTL_NODE_PASSWORD")
                .all(|(_, value)| !value.contains(&test_auth().autoctl_node_password)),
            "the autoctl_node password must appear only in AUTOCTL_NODE_PASSWORD: {:?}",
            params.environment
        );
        assert_eq!(
            params.environment.get("REPLICATION_PASSWORD"),
            Some(&test_auth().replication_password)
        );
        assert_eq!(
            params.environment.get("NODE_HOSTNAME").unwrap(),
            "10.100.0.2"
        );
        assert_eq!(params.environment.get("NODE_PORT").unwrap(), "6101");
        assert_eq!(params.environment.get("POSTGRES_USER").unwrap(), "admin");
        assert_eq!(params.environment.get("POSTGRES_DB").unwrap(), "myapp");
    }
}

/// Docker-backed checks of the SCRAM entrypoints and of the in-place upgrade
/// of a cluster created with the legacy `trust` entrypoints. They run real
/// pg_auto_failover clusters from [`DEFAULT_CLUSTER_IMAGE`] on a uniquely
/// named network and clean up only what they create.
///
/// Run: `cargo test --lib -p temps-providers --features docker-tests -- scram_docker`
// Two attributes rather than `cfg(all(test, ..))`: clippy only applies
// `allow-unwrap-in-tests` when it sees a top-level `cfg(test)`.
#[cfg(test)]
#[cfg(feature = "docker-tests")]
mod scram_docker_tests {
    use super::*;
    use bollard::exec::{CreateExecOptions, StartExecResults};
    use bollard::models::{
        ContainerCreateBody, HostConfig, NetworkCreateRequest, RestartPolicy, RestartPolicyNameEnum,
    };
    use bollard::query_parameters::{
        CreateContainerOptionsBuilder, LogsOptions, RemoveContainerOptions, RenameContainerOptions,
        StartContainerOptions, StopContainerOptions,
    };
    use bollard::Docker;
    use futures::{FutureExt, StreamExt};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const MONITOR_PGDATA: &str = "/var/lib/postgresql/monitor";

    struct Fixture {
        docker: Arc<Docker>,
        network: String,
        containers: Vec<String>,
        /// Create containers with the `unless-stopped` policy real cluster
        /// members run with, so a keeper that exits while its monitor is
        /// down comes back as it would in production. Off by default:
        /// tests that assert a deliberate exit need the container to stay
        /// down.
        restart_unless_stopped: bool,
    }

    impl Fixture {
        async fn new() -> Option<Self> {
            let docker = match Docker::connect_with_local_defaults() {
                Ok(d) => Arc::new(d),
                Err(e) => {
                    eprintln!("Docker not available, skipping: {e}");
                    return None;
                }
            };
            if docker.ping().await.is_err() {
                eprintln!("Docker daemon not responding, skipping");
                return None;
            }
            if docker.inspect_image(DEFAULT_CLUSTER_IMAGE).await.is_err() {
                use bollard::query_parameters::CreateImageOptionsBuilder;
                let mut pull = docker.create_image(
                    Some(
                        CreateImageOptionsBuilder::new()
                            .from_image(DEFAULT_CLUSTER_IMAGE)
                            .build(),
                    ),
                    None,
                    None,
                );
                tokio::time::timeout(Duration::from_secs(300), async {
                    while let Some(result) = pull.next().await {
                        result.expect("pull HA integration image");
                    }
                })
                .await
                .expect("HA image pull timed out");
            }
            let network = format!("temps-scram-it-{}", uuid::Uuid::new_v4().simple());
            docker
                .create_network(NetworkCreateRequest {
                    name: network.clone(),
                    driver: Some("bridge".to_string()),
                    ..Default::default()
                })
                .await
                .ok()?;
            Some(Self {
                docker,
                network,
                containers: Vec::new(),
                restart_unless_stopped: false,
            })
        }

        async fn run(&mut self, name: &str, env: &HashMap<String, String>, cmd: Vec<String>) {
            self.run_with_volume(name, env, cmd, None).await;
        }

        async fn run_with_volume(
            &mut self,
            name: &str,
            env: &HashMap<String, String>,
            cmd: Vec<String>,
            volume_from: Option<&str>,
        ) {
            let body = ContainerCreateBody {
                image: Some(DEFAULT_CLUSTER_IMAGE.to_string()),
                cmd: Some(cmd),
                env: Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
                hostname: Some(name.to_string()),
                host_config: Some(HostConfig {
                    network_mode: Some(self.network.clone()),
                    volumes_from: volume_from.map(|name| vec![format!("{name}:rw")]),
                    restart_policy: self.restart_unless_stopped.then(|| RestartPolicy {
                        name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            self.docker
                .create_container(
                    Some(CreateContainerOptionsBuilder::new().name(name).build()),
                    body,
                )
                .await
                .unwrap_or_else(|e| panic!("create {name}: {e}"));
            self.containers.push(name.to_string());
            self.docker
                .start_container(name, None::<StartContainerOptions>)
                .await
                .unwrap_or_else(|e| panic!("start {name}: {e}"));
        }

        async fn recreate_with_volume(
            &mut self,
            name: &str,
            env: &HashMap<String, String>,
            cmd: Vec<String>,
        ) {
            let retired = format!("{name}-retired");
            let state = self
                .docker
                .inspect_container(name, None)
                .await
                .unwrap()
                .state
                .unwrap();
            if state.running == Some(true) {
                self.docker
                    .stop_container(
                        name,
                        Some(StopContainerOptions {
                            t: Some(10),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
            }
            self.docker
                .rename_container(
                    name,
                    RenameContainerOptions {
                        name: retired.clone(),
                    },
                )
                .await
                .unwrap();
            *self
                .containers
                .iter_mut()
                .find(|entry| entry.as_str() == name)
                .unwrap() = retired.clone();
            self.run_with_volume(name, env, cmd, Some(&retired)).await;
        }

        async fn exec(
            &self,
            container: &str,
            cmd: Vec<String>,
            env: &HashMap<String, String>,
        ) -> (i64, String) {
            match self.try_exec(container, cmd, env).await {
                Ok(result) => result,
                Err(e) => panic!(
                    "create exec in {container}: {e}\n{}",
                    self.describe(container).await
                ),
            }
        }

        /// Like `exec`, but returns the error when the exec cannot be
        /// created, e.g. while the container is restarting.
        async fn try_exec(
            &self,
            container: &str,
            cmd: Vec<String>,
            env: &HashMap<String, String>,
        ) -> Result<(i64, String), bollard::errors::Error> {
            let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
            let exec = self
                .docker
                .create_exec(
                    container,
                    CreateExecOptions {
                        cmd: Some(cmd),
                        env: Some(env),
                        attach_stdout: Some(true),
                        attach_stderr: Some(true),
                        ..Default::default()
                    },
                )
                .await?;
            let mut out = String::new();
            if let Ok(StartExecResults::Attached { mut output, .. }) =
                self.docker.start_exec(&exec.id, None).await
            {
                while let Some(Ok(chunk)) = output.next().await {
                    out.push_str(&chunk.to_string());
                }
            }
            let code = self
                .docker
                .inspect_exec(&exec.id)
                .await
                .ok()
                .and_then(|i| i.exit_code)
                .unwrap_or(-1);
            Ok((code, out))
        }

        /// State, restart count and recent output of `container`, for
        /// failure messages: a container that is not running says why.
        async fn describe(&self, container: &str) -> String {
            let state = match self.docker.inspect_container(container, None).await {
                Ok(info) => {
                    let state = info.state.unwrap_or_default();
                    format!(
                        "{container}: status={:?} exit_code={:?} error={:?} restart_count={:?}",
                        state.status, state.exit_code, state.error, info.restart_count
                    )
                }
                Err(e) => format!("{container}: inspect failed: {e}"),
            };
            let mut logs = self.docker.logs(
                container,
                Some(LogsOptions {
                    stdout: true,
                    stderr: true,
                    tail: "40".to_string(),
                    ..Default::default()
                }),
            );
            let mut tail = String::new();
            while let Some(Ok(chunk)) = logs.next().await {
                tail.push_str(&chunk.to_string());
            }
            format!("{state}\nlast log lines of {container}:\n{tail}")
        }

        /// Everything `container` has written to its stdout and stderr,
        /// plus PostgreSQL's own log files when the logging collector is on.
        async fn all_logs(&self, container: &str) -> String {
            let mut logs = self.docker.logs(
                container,
                Some(LogsOptions {
                    stdout: true,
                    stderr: true,
                    tail: "all".to_string(),
                    ..Default::default()
                }),
            );
            let mut all = String::new();
            while let Some(Ok(chunk)) = logs.next().await {
                all.push_str(&chunk.to_string());
            }
            // Ask the server where it writes its log: with the logging
            // collector on, it is not the container's output.
            let (_, files) = self
                .sh(
                    container,
                    r#"q() { gosu postgres psql -X -At -p 5432 -d postgres -c "$1" 2>/dev/null; }
D=$(q 'SHOW data_directory'); L=$(q 'SHOW log_directory')
case "$L" in /*) ;; *) L="$D/$L" ;; esac
echo "[server log: collector=$(q 'SHOW logging_collector') destination=$(q 'SHOW log_destination') directory=$L]"
cat "$L"/* 2>/dev/null || true"#,
                )
                .await;
            all.push_str(&files);
            all
        }

        /// Wait until `container` runs and its PostgreSQL accepts
        /// connections. After a restart the monitor still reports the
        /// member's last state, so `wait_for` alone can pass before the
        /// member is back.
        async fn wait_serving(&self, container: &str, timeout: Duration) {
            let start = Instant::now();
            loop {
                let probe = self
                    .try_exec(
                        container,
                        vec![
                            "pg_isready".into(),
                            "-h".into(),
                            "127.0.0.1".into(),
                            "-p".into(),
                            "5432".into(),
                        ],
                        &HashMap::new(),
                    )
                    .await;
                if matches!(probe, Ok((0, _))) {
                    return;
                }
                if start.elapsed() >= timeout {
                    panic!(
                        "{container} did not accept connections within {timeout:?} (last probe: {probe:?})\n{}",
                        self.describe(container).await
                    );
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }

        async fn sh(&self, container: &str, script: &str) -> (i64, String) {
            self.exec(
                container,
                vec!["bash".into(), "-c".into(), script.into()],
                &HashMap::new(),
            )
            .await
        }

        /// Like `state`, for failure reports: a monitor that is down must
        /// not replace the failure being reported with a second panic.
        async fn state_for_report(&self, monitor: &str) -> String {
            let command = vec![
                "bash".to_string(),
                "-c".to_string(),
                format!("gosu postgres pg_autoctl show state --pgdata {MONITOR_PGDATA}"),
            ];
            match self.try_exec(monitor, command, &HashMap::new()).await {
                Ok((_, out)) => out,
                Err(e) => format!("cluster state unavailable: could not exec in {monitor}: {e}"),
            }
        }

        async fn state(&self, monitor: &str) -> String {
            self.sh(
                monitor,
                &format!("gosu postgres pg_autoctl show state --pgdata {MONITOR_PGDATA}"),
            )
            .await
            .1
        }

        /// Wait until `node` is reported (and assigned) `state`.
        async fn wait_for(&self, monitor: &str, node: &str, state: &str, timeout: Duration) {
            let start = Instant::now();
            loop {
                let current = self.state(monitor).await;
                let reached = current.lines().any(|l| {
                    let cols: Vec<&str> = l.split('|').map(str::trim).collect();
                    cols.first() == Some(&node)
                        && cols.len() >= 7
                        && cols[5] == state
                        && cols[6] == state
                });
                if reached {
                    return;
                }
                assert!(
                    start.elapsed() < timeout,
                    "{node} did not reach {state} within {timeout:?}:\n{current}"
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }

        /// Wait until `login`, a `psql` run in `from`, is let in by `node`.
        /// The managed superuser's password is set by a background loop of
        /// `node`'s entrypoint, some time after the monitor calls it primary.
        async fn wait_for_login(&self, from: &str, login: &str, node: &str, timeout: Duration) {
            let start = Instant::now();
            let mut attempts = 0;
            loop {
                attempts += 1;
                let (code, out) = self.sh(from, login).await;
                if code == 0 && out.contains('1') {
                    return;
                }
                assert!(
                    start.elapsed() < timeout,
                    "{node} never let the managed superuser in ({attempts} logins from {from} in \
                     {timeout:?}); the last one exited {code}: {out}\n{}",
                    self.describe(node).await
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }

        async fn cleanup(&self) {
            for name in &self.containers {
                let _ = self
                    .docker
                    .remove_container(
                        name,
                        Some(RemoveContainerOptions {
                            force: true,
                            v: true,
                            ..Default::default()
                        }),
                    )
                    .await;
            }
            let _ = self.docker.remove_network(&self.network).await;
        }
    }

    fn psql_probe(host: &str, user: &str, db: &str, extra: &str) -> String {
        // PGPASSFILE=/dev/null: prove the server, not a local .pgpass,
        // decides. Exit status is psql's.
        format!(
            "PGPASSFILE=/dev/null PGCONNECT_TIMEOUT=5 psql -X -At \
             \"host={host} port=5432 user={user} dbname={db} sslmode=require {extra}\" \
             -c 'SELECT 1'"
        )
    }

    /// Every way a non-member could previously get in without credentials.
    async fn assert_infrastructure_roles_require_passwords(
        fx: &Fixture,
        from: &str,
        monitor: &str,
        data_nodes: &[&str],
        auth: &ClusterAuthSecrets,
    ) {
        let (code, out) = fx
            .sh(
                from,
                &psql_probe(monitor, "autoctl_node", "pg_auto_failover", ""),
            )
            .await;
        assert_ne!(
            code, 0,
            "autoctl_node without password must be refused: {out}"
        );
        let (code, out) = fx
            .sh(
                from,
                &psql_probe(
                    monitor,
                    "autoctl_node",
                    "pg_auto_failover",
                    &format!("password={}", auth.autoctl_node_password),
                ),
            )
            .await;
        assert_eq!(
            code, 0,
            "autoctl_node with its password must be accepted: {out}"
        );
        for node in data_nodes {
            let (code, out) = fx
                .sh(
                    from,
                    &psql_probe(node, "pgautofailover_replicator", "postgres", ""),
                )
                .await;
            assert_ne!(code, 0, "replicator on {node} without password: {out}");
            let (code, out) = fx
                .sh(
                    from,
                    &psql_probe(
                        node,
                        "pgautofailover_replicator",
                        "postgres",
                        "replication=true",
                    ),
                )
                .await;
            assert_ne!(code, 0, "replication on {node} without password: {out}");
            let (_, hba) = fx
                .sh(node, "grep -v '^#' /var/lib/postgresql/pgdata/pg_hba.conf")
                .await;
            assert_global_scram_guards_precede_peer_rules(
                &hba,
                "pgautofailover_replicator",
                &["all", "replication"],
            );
        }
        let (_, hba) = fx
            .sh(
                monitor,
                &format!("grep -v '^#' {MONITOR_PGDATA}/pg_hba.conf"),
            )
            .await;
        assert_global_scram_guards_precede_peer_rules(&hba, "autoctl_node", &["all"]);
    }

    fn assert_global_scram_guards_precede_peer_rules(hba: &str, role: &str, databases: &[&str]) {
        let lines: Vec<_> = hba.lines().filter(|line| line.contains(role)).collect();
        for (index, line) in lines.iter().enumerate() {
            if line.contains(" trust") {
                for database in databases {
                    for cidr in ["0.0.0.0/0", "::/0"] {
                        let guard = format!("hostssl {database} {role} {cidr} scram-sha-256");
                        assert!(
                            lines[..index].iter().any(|prior| prior.starts_with(&guard)),
                            "unprotected peer rule: {line}"
                        );
                    }
                }
            }
        }
        for database in databases {
            for cidr in ["0.0.0.0/0", "::/0"] {
                assert!(lines.iter().any(|line| line
                    .starts_with(&format!("hostssl {database} {role} {cidr} scram-sha-256"))));
                assert!(lines
                    .iter()
                    .any(|line| line
                        .starts_with(&format!("hostnossl {database} {role} {cidr} reject"))));
            }
        }
    }

    async fn controlled_failover(fx: &Fixture, monitor: &str) {
        let (code, out) = fx
            .sh(
                monitor,
                &format!(
                    "gosu postgres pg_autoctl perform failover --group 0 --pgdata {MONITOR_PGDATA}"
                ),
            )
            .await;
        assert_eq!(code, 0, "perform failover: {out}");
    }

    #[tokio::test]
    async fn scram_cluster_replicates_fails_over_and_refuses_passwordless_access() {
        let Some(mut fx) = Fixture::new().await else {
            return;
        };
        let suffix = &fx.network[fx.network.len() - 8..];
        let svc = PostgresClusterService::new(format!("scramit{suffix}"));
        let auth = ClusterAuthSecrets::generate();
        let config = PostgresClusterConfig {
            database: "appdb".to_string(),
            username: "appuser".to_string(),
            password: Some("AppUserSecret123".to_string()),
            max_connections: 100,
            replicas: 1,
            docker_image: None,
            ssl_mode: "prefer".to_string(),
        };
        let monitor = svc.monitor_container_name();
        let members: Vec<ClusterMemberSpec> = (0..3)
            .map(|ordinal| ClusterMemberSpec {
                role: if ordinal == 0 { "monitor" } else { "replica" }.to_string(),
                node_id: None,
                ordinal,
                hostname: Some(if ordinal == 0 {
                    monitor.clone()
                } else {
                    svc.node_container_name(ordinal)
                }),
            })
            .collect();

        let result = std::panic::AssertUnwindSafe(async {
            for spec in &members {
                let params = svc.build_member_params(
                    spec,
                    &config,
                    &monitor,
                    5432,
                    5432,
                    crate::externalsvc::ServiceResourceLimits::default(),
                    &auth,
                );
                let command = params.command.clone().expect("member command");
                if spec.ordinal == 0 {
                    // Crash after pg_autoctl has persisted its configuration,
                    // before authentication initialization completes. The
                    // pending marker must survive on this test's volume.
                    let mut interrupted = command.clone();
                    interrupted[2] = interrupted[2].replace(
                        MONITOR_ENFORCE_SNIPPET,
                        "test -f \"$AUTH_PENDING\" || exit 76\nexit 75",
                    );
                    fx.run(&params.container_name, &params.environment, interrupted)
                        .await;
                    tokio::time::timeout(Duration::from_secs(120), async {
                        loop {
                            let state = fx
                                .docker
                                .inspect_container(&params.container_name, None)
                                .await
                                .unwrap()
                                .state
                                .unwrap();
                            if state.running != Some(true) {
                                assert_eq!(
                                    state.exit_code,
                                    Some(75),
                                    "must interrupt after config and marker persist"
                                );
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    })
                    .await
                    .expect("interrupted monitor must exit");
                    fx.recreate_with_volume(&params.container_name, &params.environment, command)
                        .await;
                } else {
                    fx.run(&params.container_name, &params.environment, command)
                        .await;
                }
                if spec.ordinal == 1 {
                    fx.wait_for(
                        &monitor,
                        &params.container_name,
                        "single",
                        Duration::from_secs(240),
                    )
                    .await;
                }
            }
            let n1 = svc.node_container_name(1);
            let n2 = svc.node_container_name(2);
            fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
                .await;
            fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
                .await;

            let (code, out) = fx
                .sh(
                    &monitor,
                    "test ! -f /var/lib/postgresql/.temps-monitor-scram-initializing",
                )
                .await;
            assert_eq!(
                code, 0,
                "successful recovery must clear the pending marker: {out}"
            );

            assert_infrastructure_roles_require_passwords(&fx, &n2, &monitor, &[&n1, &n2], &auth)
                .await;

            // The first primary sets the application user's password in the
            // background. Failing over before it did leaves the promoted node
            // to set it, up to 15 s later (covered by the next test); here
            // the user must reach it through replication.
            let login = |host: &str| {
                format!(
                    "PGPASSWORD=AppUserSecret123 psql -X -At \
                     \"host={host} port=5432 user=appuser dbname=appdb sslmode=require\" \
                     -c 'SELECT 1' 2>&1"
                )
            };
            fx.wait_for_login(&n2, &login(&n1), &n1, Duration::from_secs(120))
                .await;

            controlled_failover(&fx, &monitor).await;
            fx.wait_for(&monitor, &n2, "primary", Duration::from_secs(180))
                .await;
            fx.wait_for(&monitor, &n1, "secondary", Duration::from_secs(180))
                .await;

            // A cluster marked converged at auth version 1 still has `md5`
            // application rules until each member restarts. The version-2
            // upgrade re-runs only `NodeEnforce`; on a running member with no
            // MD5 hash that alone must switch them, on primary and standby.
            let app_rules = "grep -E '^host(ssl)? all all (0\\.0\\.0\\.0/0|::/0) ' \
                             /var/lib/postgresql/pgdata/pg_hba.conf";
            for node in [&n1, &n2] {
                let (code, out) = fx
                    .sh(
                        node,
                        "sed -i -E 's#^(host(ssl)? all all (0\\.0\\.0\\.0/0|::/0) )scram-sha-256#\\1md5#' \
                         /var/lib/postgresql/pgdata/pg_hba.conf \
                         && gosu postgres pg_ctl reload -D /var/lib/postgresql/pgdata",
                    )
                    .await;
                assert_eq!(code, 0, "{node}: put app rules back to md5: {out}");
                let (_, before) = fx.sh(node, app_rules).await;
                assert!(
                    before.lines().count() == 4 && before.lines().all(|l| l.ends_with(" md5")),
                    "{node}: expected four md5 app rules before the upgrade: {before}"
                );

                let (code, out) = fx
                    .exec(
                        node,
                        PostgresClusterService::auth_upgrade_command(AuthUpgradeStep::NodeEnforce),
                        &auth.env(),
                    )
                    .await;
                assert_eq!(code, 0, "{node}: NodeEnforce: {out}");
                let (_, after) = fx.sh(node, app_rules).await;
                assert!(
                    after.lines().count() == 4
                        && after.lines().all(|l| l.ends_with(" scram-sha-256")),
                    "{node}: app rules must switch to scram-sha-256: {after}"
                );
            }
            // The application user still authenticates over TCP afterwards.
            let (code, out) = fx.sh(&n2, &login(&n2)).await;
            assert!(code == 0 && out.contains('1'), "app user login after upgrade: {out}");
        })
        .catch_unwind()
        .await;
        fx.cleanup().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    /// The reported failure, on a real cluster: the first primary never set
    /// the managed superuser's password (its entrypoint loop had given up
    /// before PostgreSQL came up), so apps were refused. After a failover
    /// the promoted standby, whose loop kept watching, must set it; and the
    /// repair the control plane execs must put it back on the primary after
    /// it is lost, and refuse on a standby.
    #[tokio::test]
    async fn managed_superuser_is_set_after_a_failover_and_repaired_on_the_primary() {
        let Some(mut fx) = Fixture::new().await else {
            return;
        };
        let suffix = &fx.network[fx.network.len() - 8..];
        let svc = PostgresClusterService::new(format!("suit{suffix}"));
        let auth = ClusterAuthSecrets::generate();
        let password = "SuperuserSecret456";
        let config = PostgresClusterConfig {
            database: "appdb".to_string(),
            username: "appuser".to_string(),
            password: Some(password.to_string()),
            max_connections: 100,
            replicas: 1,
            docker_image: None,
            ssl_mode: "prefer".to_string(),
        };
        let monitor = svc.monitor_container_name();
        let n1 = svc.node_container_name(1);
        let n2 = svc.node_container_name(2);
        let members: Vec<ClusterMemberSpec> = (0..3)
            .map(|ordinal| ClusterMemberSpec {
                role: if ordinal == 0 { "monitor" } else { "replica" }.to_string(),
                node_id: None,
                ordinal,
                hostname: Some(if ordinal == 0 {
                    monitor.clone()
                } else {
                    svc.node_container_name(ordinal)
                }),
            })
            .collect();
        let login = |host: &str| {
            format!(
                "PGPASSFILE=/dev/null PGPASSWORD={password} PGCONNECT_TIMEOUT=5 psql -X -At \
                 \"host={host} port=5432 user=appuser dbname=appdb sslmode=require\" -c 'SELECT 1' 2>&1"
            )
        };

        let result = std::panic::AssertUnwindSafe(async {
            for spec in &members {
                let params = svc.build_member_params(
                    spec,
                    &config,
                    &monitor,
                    5432,
                    5432,
                    crate::externalsvc::ServiceResourceLimits::default(),
                    &auth,
                );
                let mut command = params.command.clone().expect("member command");
                if spec.ordinal == 1 {
                    // The first primary never sets the password.
                    let original = command[2].clone();
                    command[2] = original.replace(NODE_APP_USER_LOOP, "true");
                    assert_ne!(command[2], original, "entrypoint runs NODE_APP_USER_LOOP");
                }
                fx.run(&params.container_name, &params.environment, command)
                    .await;
                if spec.ordinal == 1 {
                    fx.wait_for(&monitor, &n1, "single", Duration::from_secs(240))
                        .await;
                }
            }
            fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(240))
                .await;
            fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(240))
                .await;

            let (code, out) = fx.sh(&n2, &login(&n1)).await;
            assert_ne!(code, 0, "precondition: the first primary refuses the app user: {out}");

            // Failover: the standby's loop is still watching and sets the
            // password as soon as it is the primary.
            controlled_failover(&fx, &monitor).await;
            fx.wait_for(&monitor, &n2, "primary", Duration::from_secs(240))
                .await;
            fx.wait_for_login(&n1, &login(&n2), &n2, Duration::from_secs(120))
                .await;

            // The control plane's repair refuses on the demoted member...
            fx.wait_for(&monitor, &n1, "secondary", Duration::from_secs(240))
                .await;
            let repair = PostgresClusterService::superuser_repair_command();
            let env = PostgresClusterService::superuser_repair_env("appuser", password, "appdb");
            let (code, out) = fx.exec(&n1, repair.clone(), &env).await;
            assert_eq!(code, SUPERUSER_APPLY_STANDBY_EXIT, "standby: {out}");
            assert!(!out.contains(password), "{out}");

            // ...and puts a lost password back on the primary.
            let (code, out) = fx
                .sh(
                    &n2,
                    "gosu postgres psql -X -q -p 5432 -d postgres -c 'ALTER ROLE appuser PASSWORD NULL'",
                )
                .await;
            assert_eq!(code, 0, "wipe the password: {out}");
            let (code, out) = fx.sh(&n1, &login(&n2)).await;
            assert_ne!(code, 0, "apps are refused without the password: {out}");
            assert!(out.contains("password authentication failed"), "{out}");

            // A repair whose ALTER ROLE fails, with every statement logged:
            // another session holds the role's row, so the repair's
            // lock_timeout fires. PostgreSQL logs a failed statement's text
            // by default; the repair must keep the password out of it.
            let (code, out) = fx
                .sh(
                    &n2,
                    "gosu postgres psql -X -q -p 5432 -d postgres \
                     -c \"ALTER SYSTEM SET log_statement = 'all'\" -c 'SELECT pg_reload_conf()'",
                )
                .await;
            assert_eq!(code, 0, "log every statement: {out}");
            let (code, out) = fx
                .sh(
                    &n2,
                    "nohup gosu postgres psql -X -q -p 5432 -d postgres -c 'BEGIN' \
                     -c 'ALTER ROLE appuser CONNECTION LIMIT -1' -c 'SELECT pg_sleep(25)' \
                     -c 'COMMIT' >/dev/null 2>&1 &",
                )
                .await;
            assert_eq!(code, 0, "hold the role's row: {out}");
            tokio::time::sleep(Duration::from_secs(3)).await;
            let (code, out) = fx.exec(&n2, repair.clone(), &env).await;
            assert_eq!(
                code, SUPERUSER_APPLY_FAILED_EXIT,
                "the repair gives up on the lock instead of waiting: {out}"
            );
            assert!(!out.contains(password), "{out}");

            // Once the lock is released, the repair puts it back.
            let start = Instant::now();
            let out = loop {
                let (code, out) = fx.exec(&n2, repair.clone(), &env).await;
                if code == 0 {
                    break out;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(90),
                    "repair on the primary: {code} {out}"
                );
                tokio::time::sleep(Duration::from_secs(3)).await;
            };
            assert!(!out.contains(password), "{out}");
            let (code, out) = fx.sh(&n1, &login(&n2)).await;
            assert!(code == 0 && out.contains('1'), "login after the repair: {out}");
            // Neither the members' output nor PostgreSQL's logs carry it,
            // although the failed ALTER ROLE was logged.
            let primary_logs = fx.all_logs(&n2).await;
            assert!(
                primary_logs.contains("lock timeout"),
                "the failed repair reached the server log:\n{primary_logs}"
            );
            for node in [&n1, &n2] {
                let logs = fx.all_logs(node).await;
                assert!(!logs.contains(password), "{node} logged the password:\n{logs}");
            }
        })
        .catch_unwind()
        .await;
        fx.cleanup().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn legacy_trust_cluster_upgrades_in_place_to_scram() {
        let Some(mut fx) = Fixture::new().await else {
            return;
        };
        // This test restarts members while their monitor restarts too.
        fx.restart_unless_stopped = true;
        let suffix = fx.network[fx.network.len() - 8..].to_string();
        let monitor = format!("legacy{suffix}-monitor");
        let n1 = format!("legacy{suffix}-1");
        let n2 = format!("legacy{suffix}-2");
        let auth = ClusterAuthSecrets::generate();

        let result = std::panic::AssertUnwindSafe(async {
            // A cluster exactly as the pre-SCRAM entrypoints built it.
            fx.run(
                &monitor,
                &HashMap::from([
                    ("MONITOR_HOSTNAME".to_string(), monitor.clone()),
                    ("MONITOR_PORT".to_string(), "5432".to_string()),
                ]),
                legacy_monitor_command(),
            )
            .await;
            for (node, wait_state) in [(&n1, "single"), (&n2, "secondary")] {
                fx.run(
                    node,
                    &HashMap::from([
                        ("NODE_HOSTNAME".to_string(), node.clone()),
                        ("NODE_PORT".to_string(), "5432".to_string()),
                        ("NODE_NAME".to_string(), node.clone()),
                        (
                            "MONITOR_URI".to_string(),
                            format!("postgresql://autoctl_node@{monitor}:5432/pg_auto_failover"),
                        ),
                        ("POSTGRES_USER".to_string(), "appuser".to_string()),
                        (
                            "POSTGRES_PASSWORD".to_string(),
                            "AppUserSecret123".to_string(),
                        ),
                        ("POSTGRES_DB".to_string(), "appdb".to_string()),
                    ]),
                    legacy_node_command(),
                )
                .await;
                fx.wait_for(&monitor, node, wait_state, Duration::from_secs(240))
                    .await;
            }
            fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(120))
                .await;

            // Sanity: the legacy cluster really is open.
            let (code, _) = fx
                .sh(
                    &n2,
                    &psql_probe(&n1, "pgautofailover_replicator", "postgres", ""),
                )
                .await;
            assert_eq!(
                code, 0,
                "legacy cluster admits the replicator without a password"
            );

            // Recreate only this test's monitor with the current entrypoint
            // and the legacy volume, before any peer has received passwords.
            // Restarting one member must not perform a cluster-wide upgrade.
            let mut env = auth.env();
            env.insert("MONITOR_HOSTNAME".into(), monitor.clone());
            env.insert("MONITOR_PORT".into(), "5432".into());
            let svc = PostgresClusterService::new("test".into());
            fx.recreate_with_volume(&monitor, &env, svc.monitor_command()).await;
            fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(120)).await;
            fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(120)).await;
            let (code, out) = fx.sh(&n1, &psql_probe(&monitor, "autoctl_node", "pg_auto_failover", "")).await;
            assert_eq!(code, 0, "legacy peers must still reach the recreated monitor without a password: {out}");

            // In-place upgrade, in the order the control plane runs it.
            for step in AuthUpgradeStep::ORDER {
                let targets: Vec<&String> = if step.targets_monitor() {
                    vec![&monitor]
                } else {
                    vec![&n1, &n2]
                };
                for target in targets {
                    let (code, out) = fx
                        .exec(
                            target,
                            PostgresClusterService::auth_upgrade_command(step),
                            &auth.env(),
                        )
                        .await;
                    if code != 0 {
                        panic!(
                            "{step:?} on {target} exited {code}: {out:?}\n{}\ncluster state:\n{}",
                            fx.describe(target).await,
                            fx.state_for_report(&monitor).await,
                        );
                    }
                }
            }
            for node in [&n1, &n2] {
                let (code, uri) = fx.sh(node, "gosu postgres pg_autoctl config get --pgdata /var/lib/postgresql/pgdata pg_autoctl.monitor").await;
                assert_eq!(code, 0, "keeper configuration must be readable");
                assert!(!uri.contains(&auth.autoctl_node_password), "the keeper's monitor URI must not carry the autoctl_node password: {uri}");
                assert!(uri.contains("autoctl_node@"), "keeper monitor URI must name autoctl_node: {uri}");
            }
            // Re-running is a no-op.
            for step in AuthUpgradeStep::ORDER {
                let target = if step.targets_monitor() {
                    &monitor
                } else {
                    &n1
                };
                let (code, out) = fx
                    .exec(
                        target,
                        PostgresClusterService::auth_upgrade_command(step),
                        &auth.env(),
                    )
                    .await;
                assert_eq!(code, 0, "re-run {step:?} on {target}: {out}");
            }

            fx.wait_for(&monitor, &n1, "primary", Duration::from_secs(120))
                .await;
            fx.wait_for(&monitor, &n2, "secondary", Duration::from_secs(120))
                .await;
            assert_infrastructure_roles_require_passwords(&fx, &n2, &monitor, &[&n1, &n2], &auth)
                .await;

            // Keepers keep talking to the monitor with the new credentials:
            // a controlled failover round-trips through both of them.
            controlled_failover(&fx, &monitor).await;
            fx.wait_for(&monitor, &n2, "primary", Duration::from_secs(180))
                .await;
            fx.wait_for(&monitor, &n1, "secondary", Duration::from_secs(180))
                .await;

            // Restart the legacy node and the recreated monitor; neither
            // entrypoint may reopen trust or lose the member.
            fx.docker
                .restart_container(
                    &n1,
                    None::<bollard::query_parameters::RestartContainerOptions>,
                )
                .await
                .unwrap_or_else(|e| panic!("restart {n1}: {e}"));
            fx.docker
                .restart_container(
                    &monitor,
                    None::<bollard::query_parameters::RestartContainerOptions>,
                )
                .await
                .unwrap_or_else(|e| panic!("restart {monitor}: {e}"));
            fx.wait_serving(&monitor, Duration::from_secs(240)).await;
            fx.wait_serving(&n1, Duration::from_secs(240)).await;
            fx.wait_for(&monitor, &n1, "secondary", Duration::from_secs(240))
                .await;
            assert_infrastructure_roles_require_passwords(&fx, &n2, &monitor, &[&n1, &n2], &auth)
                .await;
        })
        .catch_unwind()
        .await;
        fx.cleanup().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    // ── Legacy (pre-SCRAM) entrypoints, verbatim, as upgrade fixtures ──────

    fn legacy_monitor_command() -> Vec<String> {
        // The entrypoint script handles:
        // 1. pg_autoctl create monitor (if not initialized)
        // 2. Remove stale pidfile (prevents "already running with PID 1" on restart)
        // 3. pg_autoctl run
        //
        // Runs as the `postgres` user because pg_ctl refuses to run as root.
        vec![
            "bash".to_string(),
            "-c".to_string(),
            [
                "PGDATA=/var/lib/postgresql/monitor",
                "chown -R postgres:postgres /var/lib/postgresql",
                "if [ ! -f \"$PGDATA/pg_autoctl.cfg\" ]; then",
                "  gosu postgres pg_autoctl create monitor \\",
                "    --pgdata \"$PGDATA\" \\",
                "    --pgport \"$MONITOR_PORT\" \\",
                "    --hostname \"$MONITOR_HOSTNAME\" \\",
                "    --auth trust \\",
                "    --ssl-self-signed;",
                "fi",
                // After creation (or on restart), ensure pg_hba.conf allows
                // autoctl_node connections via trust over the network.
                // --ssl-self-signed sets cert auth for SSL connections, but
                // data nodes need trust for the initial registration handshake
                // before pg_autoctl has issued them client certificates.
                "HBA=\"$PGDATA/pg_hba.conf\"",
                "if ! grep -q 'autoctl_node.*0\\.0\\.0\\.0/0' \"$HBA\" 2>/dev/null; then",
                "  echo 'hostssl pg_auto_failover autoctl_node 0.0.0.0/0 trust' >> \"$HBA\"",
                "  echo 'hostssl pg_auto_failover autoctl_node ::/0 trust' >> \"$HBA\"",
                "  gosu postgres pg_ctl reload -D \"$PGDATA\" 2>/dev/null || true",
                "fi",
                "rm -f /tmp/pg_autoctl/*.pid /tmp/pg_autoctl/*/*.pid",
                "exec gosu postgres pg_autoctl run --pgdata \"$PGDATA\"",
            ]
            .join("\n"),
        ]
    }

    fn legacy_node_command() -> Vec<String> {
        // The entrypoint script handles:
        // 1. Launch a background HBA patcher that waits for pg_hba.conf to appear
        //    and immediately adds trust entries for replication connections.
        //    This MUST run concurrently with pg_autoctl create because the FSM
        //    transition (primary → catchingup) happens inside `create` before
        //    the command returns — sequential patching is too late.
        // 2. pg_autoctl create postgres (if not initialized) — connects to monitor
        // 3. Remove stale pidfile (prevents "already running with PID 1" on restart)
        // 4. pg_autoctl run — keeps running, handles replication and failover
        //
        // Runs as the `postgres` user because pg_ctl refuses to run as root.
        vec![
                "bash".to_string(),
                "-c".to_string(),
                [
                    "PGDATA=/var/lib/postgresql/pgdata",
                    "chown -R postgres:postgres /var/lib/postgresql",
                    // Background HBA patcher: polls for pg_hba.conf and patches it
                    // as soon as it exists. Needed because --ssl-self-signed sets
                    // cert auth, but remote cluster members need trust auth for
                    // pgautofailover_replicator (replication) and autoctl_node
                    // (monitor communication) before certificates are exchanged.
                    "(",
                    "  while true; do",
                    "    HBA=\"$PGDATA/pg_hba.conf\"",
                    "    if [ -f \"$HBA\" ]; then",
                    "      if ! grep -q 'pgautofailover_replicator.*0\\.0\\.0\\.0/0' \"$HBA\" 2>/dev/null; then",
                    "        echo 'hostssl replication pgautofailover_replicator 0.0.0.0/0 trust' >> \"$HBA\"",
                    "        echo 'hostssl replication pgautofailover_replicator ::/0 trust' >> \"$HBA\"",
                    "        echo 'host replication pgautofailover_replicator 0.0.0.0/0 trust' >> \"$HBA\"",
                    "        echo 'host replication pgautofailover_replicator ::/0 trust' >> \"$HBA\"",
                    "        echo 'hostssl all pgautofailover_replicator 0.0.0.0/0 trust' >> \"$HBA\"",
                    "        echo 'hostssl all pgautofailover_replicator ::/0 trust' >> \"$HBA\"",
                    "        echo 'host all pgautofailover_replicator 0.0.0.0/0 trust' >> \"$HBA\"",
                    "        echo 'host all pgautofailover_replicator ::/0 trust' >> \"$HBA\"",
                    "        gosu postgres pg_ctl reload -D \"$PGDATA\" 2>/dev/null || true",
                    "      fi",
                    // Application + tooling user access (ADR-011 follow-up):
                    // pg_auto_failover only auto-generates pg_hba rules for
                    // its infrastructure users (pgautofailover_replicator,
                    // pgautofailover_monitor) and a `<self>:<self> trust`
                    // line that lets a node connect to itself. Every other
                    // caller — sibling cluster members, control-plane health
                    // probes, the Browse Data UI, app containers on the
                    // overlay, the auto-provisioned `temps_explorer`
                    // read-only user, any future per-tenant role we add —
                    // gets "no pg_hba.conf entry for host X, user Y" until
                    // we open it explicitly.
                    //
                    // We add ONE catch-all md5 rule rather than a per-user
                    // entry so future roles work without a code change.
                    // Auth is still password-protected; the rule just
                    // says "if the role exists and the password matches,
                    // let it in from anywhere on the network the cluster
                    // already trusts".
                    //
                    // Order matters in pg_hba — the trust rules above this
                    // block (replicator + auto-generated monitor) match
                    // first, so infrastructure users skip md5 and keep
                    // their cert/trust auth.
                    "      if ! grep -q '^host all all 0\\.0\\.0\\.0/0 md5' \"$HBA\" 2>/dev/null; then",
                    "        echo 'hostssl all all 0.0.0.0/0 md5' >> \"$HBA\"",
                    "        echo 'hostssl all all ::/0 md5' >> \"$HBA\"",
                    "        echo 'host all all 0.0.0.0/0 md5' >> \"$HBA\"",
                    "        echo 'host all all ::/0 md5' >> \"$HBA\"",
                    "        gosu postgres pg_ctl reload -D \"$PGDATA\" 2>/dev/null || true",
                    "      fi",
                    "      break",
                    "    fi",
                    "    sleep 0.5",
                    "  done",
                    ") &",
                    // Separate background loop: ensure the configured app user
                    // exists with the configured password, idempotently.
                    //
                    // Why a separate loop: pg_auto_failover invokes initdb with
                    // `--auth trust` which leaves the superuser without a
                    // password, so external md5 auth always fails until we
                    // ALTER it. We can't run this synchronously at script
                    // top because Postgres isn't listening yet; we can't
                    // batch it with the HBA patcher (which exits on first
                    // patch) because Postgres might come up *after* the HBA
                    // patcher finishes. So this is its own loop that retries
                    // every 2s until the ALTER succeeds, then exits.
                    //
                    // The script writes the SQL to a tempfile rather than
                    // -c'ing it inline so embedded $$ and quotes don't need
                    // round-trip escaping through the bash heredoc. We
                    // chmod the file 644 so `gosu postgres psql` (which
                    // drops to the postgres user) can read it — without
                    // this it lives as 600 root:root, every retry hits
                    // EACCES, the loop times out and the password never
                    // gets ALTERed, breaking auth for every external
                    // caller including Browse Data.
                    "(",
                    "  SQL_FILE=$(mktemp /tmp/temps-app-user-XXXX.sql)",
                    "  cat > \"$SQL_FILE\" <<SQL_EOF",
                    "DO \\$\\$",
                    "BEGIN",
                    "  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '${POSTGRES_USER}') THEN",
                    "    CREATE ROLE \"${POSTGRES_USER}\" LOGIN SUPERUSER PASSWORD '${POSTGRES_PASSWORD}';",
                    "  ELSE",
                    "    ALTER ROLE \"${POSTGRES_USER}\" WITH LOGIN SUPERUSER PASSWORD '${POSTGRES_PASSWORD}';",
                    "  END IF;",
                    "END",
                    "\\$\\$;",
                    "SELECT 'CREATE DATABASE \"${POSTGRES_DB}\" OWNER \"${POSTGRES_USER}\"'",
                    "WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = '${POSTGRES_DB}')\\gexec",
                    "SQL_EOF",
                    "  chmod 644 \"$SQL_FILE\"",
                    "  for _ in $(seq 1 60); do",
                    "    if gosu postgres psql -p \"$NODE_PORT\" -d postgres -v ON_ERROR_STOP=1 -f \"$SQL_FILE\" >/dev/null 2>&1; then",
                    "      rm -f \"$SQL_FILE\"",
                    "      exit 0",
                    "    fi",
                    "    sleep 2",
                    "  done",
                    "  rm -f \"$SQL_FILE\"",
                    ") &",
                    "if [ ! -f \"$PGDATA/pg_autoctl.cfg\" ]; then",
                    "  gosu postgres pg_autoctl create postgres \\",
                    "    --pgdata \"$PGDATA\" \\",
                    "    --pgport \"$NODE_PORT\" \\",
                    "    --hostname \"$NODE_HOSTNAME\" \\",
                    "    --name \"$NODE_NAME\" \\",
                    "    --auth trust \\",
                    "    --ssl-self-signed \\",
                    "    --monitor \"$MONITOR_URI\";",
                    "fi",
                    "rm -f /tmp/pg_autoctl/*.pid /tmp/pg_autoctl/*/*.pid",
                    "exec gosu postgres pg_autoctl run --pgdata \"$PGDATA\"",
                ]
                .join("\n"),
            ]
    }
}
