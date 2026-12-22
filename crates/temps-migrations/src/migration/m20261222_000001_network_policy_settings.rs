// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Instance-wide network policy settings (ADR-052 §4: "an environment may
//! opt into default-deny").
//!
//! `network_policy_settings` is a single row (`id = 0`), like
//! `network_policy_state`. A table rather than a column on an existing one:
//! the value configures the instance, not a node or a workload, and the
//! trigger below has to read it in SQL.
//!
//! - `default_environment_egress` (`open | restricted`, default `open`): the
//!   egress profile an environment starts with. `open` is what every
//!   environment had before this migration, so an upgrade changes nothing.
//!   `none` is deliberately not accepted here: an instance where every new
//!   environment reaches nothing, not even the services linked to it, is not
//!   a default anyone can deploy onto; `none` stays available per
//!   environment.
//!
//! The default is applied by a row trigger on `environments`, in the same
//! statement that creates the environment, so every path that creates one
//! (the API, a preview, a project's first environment) gets it and no
//! environment exists for a moment with a wider profile than the instance
//! asked for. With `open` the trigger writes nothing: an environment without
//! a profile row has the kind's default, exactly as before.
//!
//! Existing environments are never touched: no backfill. Changing the
//! setting later changes what the *next* environment starts with.
//!
//! `network_policy_kind_revisions` holds, per kind of workload, the
//! `network_policy_state.revision` at which its rules or profiles last
//! changed. A node confirms the revision it put in force, and only a node
//! that confirmed this one or a later one is reported as enforcing. The
//! shared revision alone would not do: it also moves with every sandbox,
//! service member and name record, so a busy instance would never catch up.
//! A link counts for both of its ends: it is one rule on its subject and also
//! what lets that subject reach the service.
//! The row trigger takes its number while holding the state row's lock, so
//! revisions are ordered as they commit and a node that read an earlier one
//! cannot pass for having seen the change.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// The statements `up` runs, in order. Idempotent.
pub fn up_sql() -> Vec<&'static str> {
    vec![
        "CREATE TABLE IF NOT EXISTS network_policy_settings ( \
             id SMALLINT PRIMARY KEY DEFAULT 0 CHECK (id = 0), \
             default_environment_egress TEXT NOT NULL DEFAULT 'open' \
                 CONSTRAINT network_policy_settings_default_environment_egress_valid \
                 CHECK (default_environment_egress IN ('open', 'restricted')), \
             updated_by INTEGER NULL REFERENCES users(id) ON DELETE SET NULL, \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now())",
        "INSERT INTO network_policy_settings (id) VALUES (0) ON CONFLICT (id) DO NOTHING",
        "CREATE OR REPLACE FUNCTION network_policy_environment_default_profile() RETURNS trigger AS $$ \
         BEGIN \
             INSERT INTO network_policy_profiles (subject_kind, subject_id, egress) \
             SELECT 'deployment', NEW.id, s.default_environment_egress \
             FROM network_policy_settings s \
             WHERE s.id = 0 AND s.default_environment_egress <> 'open' \
             ON CONFLICT (subject_kind, subject_id) DO NOTHING; \
             RETURN NEW; \
         END $$ LANGUAGE plpgsql",
        "DROP TRIGGER IF EXISTS environments_network_policy_default_profile ON environments",
        "CREATE TRIGGER environments_network_policy_default_profile \
             AFTER INSERT ON environments \
             FOR EACH ROW EXECUTE FUNCTION network_policy_environment_default_profile()",
        "CREATE TABLE IF NOT EXISTS network_policy_kind_revisions ( \
             subject_kind TEXT PRIMARY KEY, \
             revision BIGINT NOT NULL)",
        // A link is one rule on its subject and compiles into an ingress rule on
        // its peer as well, so it changes the policy of both kinds.
        "CREATE OR REPLACE FUNCTION network_policy_link_peer_kind( \
             origin TEXT, peer_kind TEXT, peer_ref TEXT) RETURNS TEXT AS $$ \
             SELECT CASE \
                 WHEN origin <> 'link' THEN NULL \
                 WHEN peer_kind = 'service' THEN 'service' \
                 WHEN peer_kind = 'workload' THEN split_part(peer_ref, '/', 1) \
             END \
         $$ LANGUAGE sql IMMUTABLE",
        "CREATE OR REPLACE FUNCTION network_policy_bump_kind_revision() RETURNS trigger AS $$ \
         DECLARE \
             changed BIGINT; \
             kinds TEXT[] := '{}'; \
         BEGIN \
             IF TG_OP <> 'DELETE' THEN \
                 kinds := array_append(kinds, NEW.subject_kind); \
             END IF; \
             IF TG_OP <> 'INSERT' THEN \
                 kinds := array_append(kinds, OLD.subject_kind); \
             END IF; \
             IF TG_TABLE_NAME = 'network_policy_rules' THEN \
                 IF TG_OP <> 'DELETE' THEN \
                     kinds := array_append(kinds, \
                         network_policy_link_peer_kind(NEW.origin, NEW.peer_kind, NEW.peer_ref)); \
                 END IF; \
                 IF TG_OP <> 'INSERT' THEN \
                     kinds := array_append(kinds, \
                         network_policy_link_peer_kind(OLD.origin, OLD.peer_kind, OLD.peer_ref)); \
                 END IF; \
             END IF; \
             INSERT INTO network_policy_state AS s (id, revision) VALUES (0, 1) \
             ON CONFLICT (id) DO UPDATE SET revision = s.revision + 1, updated_at = now() \
             RETURNING s.revision INTO changed; \
             INSERT INTO network_policy_kind_revisions AS k (subject_kind, revision) \
             SELECT DISTINCT touched.kind, changed FROM unnest(kinds) AS touched(kind) \
             WHERE touched.kind IS NOT NULL \
             ON CONFLICT (subject_kind) DO UPDATE SET revision = EXCLUDED.revision; \
             RETURN NULL; \
         END $$ LANGUAGE plpgsql",
        "DROP TRIGGER IF EXISTS network_policy_rules_kind_revision ON network_policy_rules",
        "CREATE TRIGGER network_policy_rules_kind_revision \
             AFTER INSERT OR UPDATE OR DELETE ON network_policy_rules \
             FOR EACH ROW EXECUTE FUNCTION network_policy_bump_kind_revision()",
        "DROP TRIGGER IF EXISTS network_policy_profiles_kind_revision ON network_policy_profiles",
        "CREATE TRIGGER network_policy_profiles_kind_revision \
             AFTER INSERT OR UPDATE OR DELETE ON network_policy_profiles \
             FOR EACH ROW EXECUTE FUNCTION network_policy_bump_kind_revision()",
    ]
}

/// Removes the triggers, their functions and the tables. Profile rows the
/// default's trigger wrote stay: they are ordinary per-environment profiles by then, and
/// dropping them would silently widen what those environments reach.
pub fn down_sql() -> Vec<&'static str> {
    vec![
        "DROP TRIGGER IF EXISTS network_policy_profiles_kind_revision ON network_policy_profiles",
        "DROP TRIGGER IF EXISTS network_policy_rules_kind_revision ON network_policy_rules",
        "DROP FUNCTION IF EXISTS network_policy_bump_kind_revision()",
        "DROP FUNCTION IF EXISTS network_policy_link_peer_kind(TEXT, TEXT, TEXT)",
        "DROP TABLE IF EXISTS network_policy_kind_revisions",
        "DROP TRIGGER IF EXISTS environments_network_policy_default_profile ON environments",
        "DROP FUNCTION IF EXISTS network_policy_environment_default_profile()",
        "DROP TABLE IF EXISTS network_policy_settings",
    ]
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        for sql in up_sql() {
            conn.execute_unprepared(sql).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        for sql in down_sql() {
            conn.execute_unprepared(sql).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_open_so_an_upgrade_changes_nothing() {
        let sql = up_sql().join("\n");
        assert!(sql.contains("default_environment_egress TEXT NOT NULL DEFAULT 'open'"));
        assert!(
            sql.contains("s.default_environment_egress <> 'open'"),
            "with the default the trigger writes no profile row"
        );
    }

    #[test]
    fn none_is_not_an_instance_default() {
        let sql = up_sql().join("\n");
        assert!(sql.contains("CHECK (default_environment_egress IN ('open', 'restricted'))"));
    }

    #[test]
    fn down_removes_everything_up_creates() {
        let up = up_sql().join("\n");
        let down = down_sql().join("\n");
        for object in [
            "network_policy_settings",
            "network_policy_environment_default_profile",
            "environments_network_policy_default_profile",
            "network_policy_kind_revisions",
            "network_policy_bump_kind_revision",
            "network_policy_rules_kind_revision",
            "network_policy_profiles_kind_revision",
        ] {
            assert!(up.contains(object), "up creates {object}");
            assert!(down.contains(object), "down removes {object}");
        }
        assert!(
            !down.contains("DELETE")
                && !down.contains("DROP TABLE IF EXISTS network_policy_profiles"),
            "down never widens an environment's profile"
        );
    }
}
