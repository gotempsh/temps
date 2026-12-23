// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Second-person approvals for sensitive changes (ADR-136).
//!
//! Four tables, all new, so no existing row changes meaning:
//!
//! - `approval_settings` is the instance's one settings row (`id = 1`),
//!   created here with `enabled = false`: approvals are off, which is how
//!   every existing installation stays after this migration. The row exists
//!   from the start so that a change nobody was asked about can lock it until
//!   it commits, and approvals are not turned on in between. It is a table of
//!   typed columns rather than a key in the `settings` JSON document because turning
//!   it off is itself a gated change with its own write path and audit event.
//! - `approval_requests` holds a change waiting for a second person: who
//!   asked, which action, the request to run again on approval (its body
//!   encrypted, since a request may carry values such as variables), who
//!   decided and when it expires. Deleting the requester's account or the
//!   project deletes their open requests with them.
//! - `user_mfa_enrollments` records when each account's second factor was
//!   switched on, so a newly enrolled factor cannot approve straight away. A
//!   trigger on `users` keeps it, so every path that enables or disables a
//!   factor is covered, including ones written later. Accounts enrolled before
//!   this migration get their row's `updated_at`, the latest moment the factor
//!   can have been enabled; `users` is small, so this runs in the migration.
//!   The trigger's function keeps the `search_path` it was created with, so
//!   it still finds `user_mfa_enrollments` when a backup restore loads
//!   `users` with an empty `search_path`, as `pg_dump` archives do, and in
//!   the per-test schemas of `TestDatabase`.
//! - `user_password_recipients` records everyone who was shown a password of
//!   an account by approving its reset; they and that account are not two
//!   people. `approval_request_id` is not a foreign key, because the record
//!   has to outlive the request.
//!
//! `down` drops all four and the trigger. Open requests are lost; nothing
//! else references them.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
CREATE TABLE IF NOT EXISTS approval_settings (
    id integer PRIMARY KEY DEFAULT 1,
    enabled boolean NOT NULL DEFAULT false,
    approver_mfa_min_age_hours integer NOT NULL DEFAULT 24,
    request_ttl_hours integer NOT NULL DEFAULT 24,
    updated_by integer REFERENCES users(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT approval_settings_single_row CHECK (id = 1),
    CONSTRAINT approval_settings_mfa_min_age CHECK (approver_mfa_min_age_hours BETWEEN 0 AND 8760),
    CONSTRAINT approval_settings_request_ttl CHECK (request_ttl_hours BETWEEN 1 AND 720)
);
INSERT INTO approval_settings (id) VALUES (1) ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS approval_requests (
    id serial PRIMARY KEY,
    action text NOT NULL,
    status text NOT NULL DEFAULT 'pending',
    requester_kind text NOT NULL,
    requested_by integer REFERENCES users(id) ON DELETE CASCADE,
    requester_credential_id integer,
    project_id integer REFERENCES projects(id) ON DELETE CASCADE,
    environment_id integer,
    target_user_id integer REFERENCES users(id) ON DELETE CASCADE,
    required_permission text NOT NULL,
    requester_grant text NOT NULL,
    summary text NOT NULL,
    details jsonb NOT NULL DEFAULT '[]'::jsonb,
    sealed_details_encrypted text,
    request_method text NOT NULL,
    request_uri text NOT NULL,
    request_digest text NOT NULL,
    request_body_encrypted text NOT NULL,
    precondition text,
    decided_by integer REFERENCES users(id) ON DELETE SET NULL,
    decision_note text,
    result_status integer,
    error text,
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    decided_at timestamptz,
    finished_at timestamptz,
    audit_due_at timestamptz,
    CONSTRAINT approval_requests_status CHECK (
        status IN ('pending', 'executing', 'executed', 'failed', 'interrupted', 'rejected',
                   'cancelled', 'expired')
    )
);
CREATE INDEX IF NOT EXISTS approval_requests_status_created_idx
    ON approval_requests (status, created_at DESC);
CREATE INDEX IF NOT EXISTS approval_requests_requested_by_idx
    ON approval_requests (requested_by, status);
CREATE INDEX IF NOT EXISTS approval_requests_project_idx
    ON approval_requests (project_id, status);
CREATE INDEX IF NOT EXISTS approval_requests_target_user_idx
    ON approval_requests (target_user_id, decided_at DESC) WHERE target_user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS approval_requests_audit_due_idx
    ON approval_requests (audit_due_at) WHERE audit_due_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS user_mfa_enrollments (
    user_id integer PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    enrolled_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO user_mfa_enrollments (user_id, enrolled_at)
    SELECT id, updated_at FROM users WHERE mfa_enabled
    ON CONFLICT (user_id) DO NOTHING;

CREATE TABLE IF NOT EXISTS user_password_recipients (
    user_id integer NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    recipient_id integer NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    approval_request_id integer NOT NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, recipient_id)
);

CREATE OR REPLACE FUNCTION temps_track_mfa_enrollment() RETURNS trigger
    LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
BEGIN
    IF NEW.mfa_enabled THEN
        IF TG_OP = 'INSERT' OR NOT OLD.mfa_enabled THEN
            INSERT INTO user_mfa_enrollments (user_id, enrolled_at)
                VALUES (NEW.id, now())
                ON CONFLICT (user_id) DO UPDATE SET enrolled_at = EXCLUDED.enrolled_at;
        END IF;
    ELSIF TG_OP = 'UPDATE' AND OLD.mfa_enabled THEN
        DELETE FROM user_mfa_enrollments WHERE user_id = NEW.id;
    END IF;
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS users_track_mfa_enrollment ON users;
CREATE TRIGGER users_track_mfa_enrollment
    AFTER INSERT OR UPDATE OF mfa_enabled ON users
    FOR EACH ROW EXECUTE FUNCTION temps_track_mfa_enrollment();
"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
DROP TRIGGER IF EXISTS users_track_mfa_enrollment ON users;
DROP FUNCTION IF EXISTS temps_track_mfa_enrollment();
DROP TABLE IF EXISTS user_password_recipients;
DROP TABLE IF EXISTS user_mfa_enrollments;
DROP TABLE IF EXISTS approval_requests;
DROP TABLE IF EXISTS approval_settings;
"#,
            )
            .await?;
        Ok(())
    }
}
