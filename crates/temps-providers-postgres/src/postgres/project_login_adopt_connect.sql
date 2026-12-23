-- SPDX-FileCopyrightText: 2024-2026 Temps Contributors
-- SPDX-License-Identifier: MIT OR Apache-2.0

-- Preserve the access of existing ordinary logins when removing PUBLIC's
-- CONNECT grant. Other project logins must not get a database-level grant
-- through PUBLIC or keep a grant tied to a previous use of this name.
DO $temps$
DECLARE
    app_db pg_catalog.pg_database%ROWTYPE;
    ordinary_logins text;
    prior_project_logins text;
BEGIN
    SELECT * INTO STRICT app_db FROM pg_catalog.pg_database WHERE datname = current_database();
    IF EXISTS (
        SELECT 1
        FROM pg_catalog.aclexplode(coalesce(app_db.datacl, pg_catalog.acldefault('d', app_db.datdba)))
        WHERE grantee = 0 AND privilege_type = 'CONNECT'
    ) THEN
        SELECT string_agg(pg_catalog.quote_ident(rolname), ', ' ORDER BY rolname)
        INTO ordinary_logins
        FROM pg_catalog.pg_roles
        WHERE rolcanlogin AND NOT rolsuper AND rolname !~ '^temps_project_[a-f0-9]{32}$';
        IF ordinary_logins IS NOT NULL THEN
            EXECUTE pg_catalog.format('GRANT CONNECT ON DATABASE %I TO %s', app_db.datname, ordinary_logins);
        END IF;
    END IF;

    EXECUTE pg_catalog.format('REVOKE CONNECT ON DATABASE %I FROM PUBLIC', app_db.datname);
    SELECT string_agg(DISTINCT pg_catalog.quote_ident(r.rolname), ', ')
    INTO prior_project_logins
    FROM pg_catalog.aclexplode(app_db.datacl) permission
    JOIN pg_catalog.pg_roles r ON r.oid = permission.grantee
    WHERE permission.privilege_type = 'CONNECT' AND r.oid <> app_db.datdba
        AND r.rolname ~ '^temps_project_[a-f0-9]{32}$';
    IF prior_project_logins IS NOT NULL THEN
        EXECUTE pg_catalog.format('REVOKE CONNECT ON DATABASE %I FROM %s', app_db.datname, prior_project_logins);
    END IF;
END
$temps$;
