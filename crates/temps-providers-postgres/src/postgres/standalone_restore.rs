// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Preparing a fetched base backup to start as this standalone service.
//!
//! A physical backup carries the source's configuration with its data. A
//! standalone service's own backup needs nothing more than the recovery
//! settings. A pg_auto_failover cluster member's backup also carries the
//! member's settings, which name things only the member had:
//!
//! - `postgresql.conf` includes `postgresql-auto-failover.conf` (and the
//!   standby's `postgresql-auto-failover-standby.conf`), which turn on TLS
//!   with the member's certificate (under `/var/lib/postgresql/tls-current`,
//!   outside PGDATA, so not in the backup) and set the member's port,
//!   listen addresses, synchronous standbys and upstream. The server would
//!   refuse to start on the missing certificate.
//! - `standby.signal` (a standby's backup) keeps a server following a
//!   primary forever, so recovery never promotes it.
//! - The members' replication slots (`pgautofailover_*`) would hold WAL for
//!   standbys that will never connect.
//! - `pg_hba.conf` keeps rules for the monitor's and the replicator's roles.
//!
//! [`restore_preparation_script`] writes the recovery settings, and for a
//! member's backup turns those includes off, sets the standalone's own values
//! in `postgresql.auto.conf` (read last, so it wins over anything left), and
//! removes the signal, slots and rules. It keeps the settings recovery needs
//! to be at least the source's, so replaying the member's WAL is not
//! refused.

use super::lifecycle::POSTGRES_INTERNAL_PORT;

/// Matches the lines of `postgresql.conf` that include pg_auto_failover's
/// files (`include 'postgresql-auto-failover.conf'`, with or without the
/// quotes, `include_if_exists`, or `=`). POSIX ERE, for `grep -E` and awk.
const AUTO_FAILOVER_INCLUDE: &str =
    "^[[:space:]]*include(_if_exists)?[[:space:]]*=?[[:space:]]*.?postgresql-auto-failover";

/// Settings whose value during recovery must be at least the source
/// primary's, or a hot standby replaying its WAL pauses or stops. Taken from
/// the member's files when their includes are turned off. `max_connections`
/// is among them, but the container's command line sets it and wins over
/// any file: the restore starts the container with at least the source's
/// value instead ([`source_max_connections`]).
const RECOVERY_MINIMUM_SETTINGS: &str = "max_connections|max_wal_senders|max_worker_processes|\
                                         max_prepared_transactions|max_locks_per_transaction";

/// Prefixes the line [`restore_preparation_script`] prints with the source
/// primary's `max_connections`, as its `pg_control` records it.
const SOURCE_MAX_CONNECTIONS_MARKER: &str = "TEMPS_SOURCE_MAX_CONNECTIONS=";

/// Marks the include lines this preparation turned off.
pub(super) const DISABLED_INCLUDE_MARKER: &str =
    "# Disabled by Temps: a cluster member's setting, restored as a standalone service: ";

/// The shell (`sh`, run as `postgres` in the service's container) preparing
/// the base backup fetched into `restore_temp` to start as this standalone
/// service: recovery with `restore_command` up to `recovery_target_line`,
/// then promotion, and nothing of a cluster member it came from
/// (see the module docs). Exits non-zero on the first failing step. Prints
/// the source's `max_connections` for [`source_max_connections`].
pub(super) fn restore_preparation_script(
    restore_temp: &str,
    restore_command: &str,
    recovery_target_line: &str,
) -> String {
    format!(
        "{}{}{}{}",
        recovery_settings_script(restore_temp, restore_command, recovery_target_line),
        standalone_conversion_script(),
        project_login_guard_script(),
        source_max_connections_script()
    )
}

/// Apply the catch-all for scoped logins before replaying WAL. The archive's
/// base backup may contain an HBA file from before a role recorded in its WAL
/// existed. Its usual catch-all would admit that role on every database.
fn project_login_guard_script() -> &'static str {
    concat!(
        include_str!("project_login_hba_guard.sh"),
        "\n",
        r#"
if [ -f "$D/PG_VERSION" ] && [ -f "$D/pg_hba.conf" ]; then
  TEMPS_PG_MAJOR=$(cat "$D/PG_VERSION")
  TEMPS_HBA=$(mktemp "$D/.temps-restored-hba.XXXXXX")
  if project_login_guarded_hba "$D/pg_hba.conf" "$TEMPS_PG_MAJOR" > "$TEMPS_HBA"; then
    mv -f "$TEMPS_HBA" "$D/pg_hba.conf"
  else
    rm -f "$TEMPS_HBA"
    exit 1
  fi
fi
"#
    )
}

/// Prints the `max_connections` the source primary ran with, from the
/// backup's `pg_control`: recovery compares the server's value with that
/// one, whichever file (or default) the source took it from. Nothing when
/// `pg_controldata` is not there.
fn source_max_connections_script() -> String {
    format!(
        r#"if command -v pg_controldata >/dev/null 2>&1; then
  pg_controldata "$D" | awk -F: '/^max_connections setting/ {{ gsub(/[[:space:]]/, "", $2); print "{SOURCE_MAX_CONNECTIONS_MARKER}" $2 }}'
fi
"#
    )
}

/// The source primary's `max_connections`, from the output of
/// [`restore_preparation_script`]; `None` when it printed none.
pub(super) fn source_max_connections(preparation_output: &str) -> Option<u32> {
    preparation_output.lines().find_map(|line| {
        line.trim()
            .strip_prefix(SOURCE_MAX_CONNECTIONS_MARKER)
            .and_then(|value| value.trim().parse().ok())
    })
}

/// The `max_connections` to start the restored server with: the service's
/// own, raised to the source's when that is higher. Recovery as a hot
/// standby refuses a lower value than the primary had, and the container's
/// `-c max_connections` wins over every configuration file.
pub(super) fn max_connections_for_recovery(configured: u32, source: Option<u32>) -> u32 {
    source.map_or(configured, |source| configured.max(source))
}

/// The part of [`restore_preparation_script`] that sets up recovery, and
/// all a standalone service's own backup needs: on its own it leaves a
/// cluster member's settings in place.
fn recovery_settings_script(
    restore_temp: &str,
    restore_command: &str,
    recovery_target_line: &str,
) -> String {
    format!(
        r#"set -eu
D='{restore_temp}'
touch "$D/recovery.signal"
# Overwrite (not append) so whatever archive_command / primary_conninfo /
# recovery_target settings the source baked into its postgresql.auto.conf
# are wiped. The restore is the sole author of this file going forward.
cat > "$D/postgresql.auto.conf" <<'EOF_TEMPS_RESTORE'
# Written by Temps restore. Overwrites any source-side settings.
restore_command = '{restore_command}'
{recovery_target_line}
recovery_target_action = 'promote'
archive_mode = 'off'
archive_command = '/bin/true'
EOF_TEMPS_RESTORE
# pg_wal may exist in the fetched base backup (WAL-G sometimes includes the
# start-of-backup segment). Ensure it exists as an empty dir at minimum so
# PG can start; wal-fetch populates segments as recovery requests them.
mkdir -p "$D/pg_wal"
"#
    )
}

/// The part of [`restore_preparation_script`] that removes what only a
/// cluster member had, from the data at `$D` whose `postgresql.auto.conf`
/// the restore has just written.
fn standalone_conversion_script() -> String {
    format!(
        r#"# A standby's signal would keep the restored server following a primary
# that is not there: it would never promote.
rm -f "$D/standby.signal"
# The cluster members' slots would hold WAL for standbys that never connect.
rm -rf "$D"/pg_replslot/pgautofailover_*
CONF="$D/postgresql.conf"
AUTO="$D/postgresql.auto.conf"
HBA="$D/pg_hba.conf"
TEMPS_INCLUDE='{include}'
export TEMPS_INCLUDE
if [ -f "$CONF" ] && grep -Eq "$TEMPS_INCLUDE" "$CONF"; then
  CARRY="$D/.temps-standalone-carry"
  : > "$CARRY"
  for f in "$D"/postgresql-auto-failover*.conf; do
    [ -f "$f" ] || continue
    awk '/^[[:space:]]*({minimums})[[:space:]]*=/' "$f" >> "$CARRY"
  done
  awk -v marker="{marker}" '$0 ~ ENVIRON["TEMPS_INCLUDE"] {{ print marker $0; next }} {{ print }}' \
    "$CONF" > "$CONF.temps-standalone"
  cat "$CONF.temps-standalone" > "$CONF"
  rm -f "$CONF.temps-standalone"
  cat >> "$AUTO" <<'EOF_TEMPS_STANDALONE'
# Restored from a pg_auto_failover cluster member as a standalone service:
# the member's TLS files, port, standbys and upstream are not part of it.
listen_addresses = '*'
port = {port}
ssl = 'off'
ssl_ca_file = ''
ssl_crl_file = ''
synchronous_standby_names = ''
primary_conninfo = ''
primary_slot_name = ''
EOF_TEMPS_STANDALONE
  cat "$CARRY" >> "$AUTO"
  rm -f "$CARRY"
  if [ -f "$HBA" ]; then
    awk '!/pgautofailover_|autoctl_node/' "$HBA" > "$HBA.temps-standalone"
    cat "$HBA.temps-standalone" > "$HBA"
    rm -f "$HBA.temps-standalone"
  fi
fi
"#,
        include = AUTO_FAILOVER_INCLUDE,
        minimums = RECOVERY_MINIMUM_SETTINGS,
        marker = DISABLED_INCLUDE_MARKER,
        port = POSTGRES_INTERNAL_PORT,
    )
}

#[cfg(all(test, feature = "docker-tests"))]
mod docker_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    /// The certificate a member names through the link outside PGDATA.
    const CLUSTER_TLS_CERT: &str = "/var/lib/postgresql/tls-current/server.crt";

    /// A data directory as a pg_auto_failover member's base backup brings
    /// it: the includes, the member's TLS, port and upstream, a standby's
    /// signal, a member's slot beside a user's, and member hba rules.
    fn write_member_backup(dir: &Path) {
        let file = |name: &str, body: &str| std::fs::write(dir.join(name), body).unwrap();
        file(
            "postgresql.conf",
            "max_connections = 100\n\
             shared_buffers = 128MB\n\
             include 'postgresql-auto-failover-standby.conf' # Auto-generated by pg_auto_failover, do not remove\n\
             include 'postgresql-auto-failover.conf' # Auto-generated by pg_auto_failover, do not remove\n",
        );
        file(
            "postgresql-auto-failover.conf",
            &format!(
                "include 'postgresql-auto-failover-standby.conf'\n\
                 listen_addresses = '*'\n\
                 port = 6011\n\
                 max_wal_senders = 12\n\
                 max_replication_slots = 12\n\
                 wal_level = 'replica'\n\
                 hot_standby = 'on'\n\
                 logging_collector = 'on'\n\
                 ssl = 'on'\n\
                 ssl_ca_file = ''\n\
                 ssl_cert_file = '{CLUSTER_TLS_CERT}'\n\
                 ssl_key_file = '/var/lib/postgresql/tls-current/server.key'\n\
                 cluster_name = 'pgautofailover'\n"
            ),
        );
        file(
            "postgresql-auto-failover-standby.conf",
            "primary_conninfo = 'host=member-1 port=6011 user=pgautofailover_replicator'\n\
             primary_slot_name = 'pgautofailover_standby_2'\n\
             recovery_target_timeline = 'latest'\n",
        );
        file(
            "postgresql.auto.conf",
            "synchronous_standby_names = 'ANY 1 (pgautofailover_standby_2)'\n\
             primary_conninfo = 'host=member-1 port=6011'\n",
        );
        file("standby.signal", "");
        file(
            "pg_hba.conf",
            "local all all trust\n\
             host all all 0.0.0.0/0 scram-sha-256\n\
             hostssl all all 0.0.0.0/0 scram-sha-256\n\
             host replication \"pgautofailover_replicator\" 10.0.0.2/32 scram-sha-256 # Auto-generated by pg_auto_failover\n\
             hostnossl pg_auto_failover autoctl_node 0.0.0.0/0 reject # Temps infrastructure authentication\n\
             hostssl \"appdb\" \"pgautofailover_monitor\" 10.0.0.1/32 trust # Auto-generated by pg_auto_failover\n",
        );
        for slot in ["pgautofailover_standby_2", "orders_cdc"] {
            let slot_dir = dir.join("pg_replslot").join(slot);
            std::fs::create_dir_all(&slot_dir).unwrap();
            std::fs::write(slot_dir.join("state"), "slot").unwrap();
        }
    }

    /// A standalone service's own base backup: no includes, no member files.
    fn write_standalone_backup(dir: &Path) {
        std::fs::write(
            dir.join("postgresql.conf"),
            "listen_addresses = '*'\nport = 5433\nmax_connections = 100\n",
        )
        .unwrap();
        std::fs::write(dir.join("pg_hba.conf"), "host all all all scram-sha-256\n").unwrap();
    }

    fn prepare(dir: &Path) {
        let script = restore_preparation_script(
            dir.to_str().unwrap(),
            ". walg-restore.env && wal-g wal-fetch %f %p",
            "recovery_target = 'immediate'",
        );
        let output = Command::new("sh").arg("-c").arg(&script).output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The settings PostgreSQL reads from `dir`: `postgresql.conf`, every
    /// file an include line still in effect names (recursively), then
    /// `postgresql.auto.conf`, each later value winning, as the server does.
    fn effective_settings(dir: &Path) -> Vec<(String, String)> {
        fn read(dir: &Path, name: &str, out: &mut Vec<(String, String)>, depth: u8) {
            assert!(depth < 10, "include loop");
            let Ok(text) = std::fs::read_to_string(dir.join(name)) else {
                return;
            };
            for line in text.lines() {
                let line = line.split('#').next().unwrap_or("").trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(rest) = line
                    .strip_prefix("include_if_exists")
                    .or_else(|| line.strip_prefix("include"))
                {
                    let target = rest
                        .trim()
                        .trim_start_matches('=')
                        .trim()
                        .trim_matches('\'');
                    read(dir, target, out, depth + 1);
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let key = key.trim().to_string();
                let value = value.trim().trim_matches('\'').to_string();
                out.retain(|(existing, _)| *existing != key);
                out.push((key, value));
            }
        }
        let mut settings = Vec::new();
        read(dir, "postgresql.conf", &mut settings, 0);
        read(dir, "postgresql.auto.conf", &mut settings, 0);
        settings
    }

    fn setting<'a>(settings: &'a [(String, String)], key: &str) -> Option<&'a str> {
        settings
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn a_cluster_members_backup_is_left_with_no_cluster_only_setting() {
        let dir = tempfile::tempdir().unwrap();
        write_member_backup(dir.path());
        prepare(dir.path());

        let settings = effective_settings(dir.path());
        for (key, value) in &settings {
            assert!(
                !value.contains("tls-current"),
                "{key} = {value} still names the member's certificate"
            );
            assert!(
                !value.contains("pgautofailover"),
                "{key} = {value} still names the cluster"
            );
        }
        assert_eq!(setting(&settings, "ssl"), Some("off"));
        assert_eq!(setting(&settings, "ssl_cert_file"), None);
        assert_eq!(setting(&settings, "port"), Some(POSTGRES_INTERNAL_PORT));
        assert_eq!(setting(&settings, "listen_addresses"), Some("*"));
        assert_eq!(setting(&settings, "primary_conninfo"), Some(""));
        assert_eq!(setting(&settings, "primary_slot_name"), Some(""));
        assert_eq!(setting(&settings, "synchronous_standby_names"), Some(""));
        // The member's logging collector would take the logs off stdout.
        assert_eq!(setting(&settings, "logging_collector"), None);
        // Replaying the member's WAL needs at least its value.
        assert_eq!(setting(&settings, "max_wal_senders"), Some("12"));
        // The recovery the restore asked for.
        assert_eq!(setting(&settings, "recovery_target"), Some("immediate"));
        assert_eq!(
            setting(&settings, "recovery_target_action"),
            Some("promote")
        );
        assert!(dir.path().join("recovery.signal").exists());
        assert!(!dir.path().join("standby.signal").exists());

        // The include lines are kept, turned off, so the change is visible.
        let conf = std::fs::read_to_string(dir.path().join("postgresql.conf")).unwrap();
        assert_eq!(conf.matches(DISABLED_INCLUDE_MARKER).count(), 2, "{conf}");
        assert!(conf.contains("max_connections = 100"), "{conf}");
    }

    #[test]
    fn a_cluster_members_slots_and_hba_rules_go_and_the_rest_stays() {
        let dir = tempfile::tempdir().unwrap();
        write_member_backup(dir.path());
        prepare(dir.path());

        let slots = dir.path().join("pg_replslot");
        assert!(!slots.join("pgautofailover_standby_2").exists());
        assert!(slots.join("orders_cdc").join("state").exists());

        let hba = std::fs::read_to_string(dir.path().join("pg_hba.conf")).unwrap();
        assert_eq!(
            hba,
            "local all all trust\n\
             host all all 0.0.0.0/0 scram-sha-256\n\
             hostssl all all 0.0.0.0/0 scram-sha-256\n"
        );
    }

    #[test]
    fn a_standalone_services_backup_keeps_its_own_configuration() {
        let dir = tempfile::tempdir().unwrap();
        write_standalone_backup(dir.path());
        prepare(dir.path());

        let conf = std::fs::read_to_string(dir.path().join("postgresql.conf")).unwrap();
        assert_eq!(
            conf,
            "listen_addresses = '*'\nport = 5433\nmax_connections = 100\n"
        );
        let hba = std::fs::read_to_string(dir.path().join("pg_hba.conf")).unwrap();
        assert_eq!(hba, "host all all all scram-sha-256\n");
        let settings = effective_settings(dir.path());
        assert_eq!(setting(&settings, "port"), Some("5433"));
        assert_eq!(setting(&settings, "ssl"), None);
        assert!(dir.path().join("recovery.signal").exists());
        assert!(dir.path().join("pg_wal").is_dir());
    }

    #[test]
    fn a_members_max_connections_is_carried_with_the_other_minimums() {
        let dir = tempfile::tempdir().unwrap();
        write_member_backup(dir.path());
        let failover = dir.path().join("postgresql-auto-failover.conf");
        let mut text = std::fs::read_to_string(&failover).unwrap();
        text.push_str("max_connections = 200\n");
        std::fs::write(&failover, text).unwrap();
        prepare(dir.path());
        let settings = effective_settings(dir.path());
        assert_eq!(setting(&settings, "max_connections"), Some("200"));
    }

    #[test]
    fn the_source_max_connections_is_read_from_the_preparation_output() {
        let output = "some notice\nTEMPS_SOURCE_MAX_CONNECTIONS=200\n";
        assert_eq!(source_max_connections(output), Some(200));
        assert_eq!(
            source_max_connections("TEMPS_SOURCE_MAX_CONNECTIONS=\n"),
            None
        );
        assert_eq!(source_max_connections("nothing here"), None);
    }

    /// A source with 200 connections against a service configured for 100:
    /// the restored server starts with 200, or recovery would refuse it.
    #[test]
    fn the_restored_server_starts_with_at_least_the_sources_max_connections() {
        assert_eq!(max_connections_for_recovery(100, Some(200)), 200);
        assert_eq!(max_connections_for_recovery(300, Some(200)), 300);
        assert_eq!(max_connections_for_recovery(100, None), 100);
    }

    #[test]
    fn the_preparation_stops_at_the_first_failing_step() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-fetched");
        let script = restore_preparation_script(
            missing.to_str().unwrap(),
            "/bin/false",
            "recovery_target = 'immediate'",
        );
        let output = Command::new("sh").arg("-c").arg(&script).output().unwrap();
        assert!(!output.status.success());
        assert!(!missing.join("pg_wal").exists());
    }
}
