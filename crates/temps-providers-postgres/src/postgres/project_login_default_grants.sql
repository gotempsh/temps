-- SPDX-FileCopyrightText: 2024-2026 Temps Contributors
-- SPDX-License-Identifier: MIT OR Apache-2.0

-- PostgreSQL uses per-creator defaults. Copy the administrator's database
-- defaults to the project creator when ownership first changes.
WITH defaults AS (
    SELECT a.defaclrole, a.defaclnamespace, a.defaclacl,
        CASE a.defaclobjtype
            WHEN 'r' THEN 'TABLES'
            WHEN 'S' THEN 'SEQUENCES'
            WHEN 'f' THEN 'FUNCTIONS'
            WHEN 'T' THEN 'TYPES'
            WHEN 'n' THEN 'SCHEMAS'
            WHEN 'L' THEN 'LARGE OBJECTS'
        END AS object_kind,
        CASE WHEN a.defaclnamespace = 0 THEN ''
            ELSE pg_catalog.format(' IN SCHEMA %I', n.nspname)
        END AS schema_clause
    FROM pg_catalog.pg_default_acl a
    JOIN pg_catalog.pg_roles owner ON owner.oid = a.defaclrole
    LEFT JOIN pg_catalog.pg_namespace n ON n.oid = a.defaclnamespace
    WHERE owner.rolname = $1 AND (n.nspname IS NULL OR n.nspname !~ '^(pg_|information_schema$)')
), commands AS (
    SELECT 0 AS placement,
        pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I REVOKE ALL ON %s FROM PUBLIC',
            $2::text, object_kind) AS command
    FROM defaults
    WHERE defaclnamespace = 0 AND object_kind IS NOT NULL
    UNION ALL
    SELECT 1,
        pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I%s GRANT %s ON %s TO %s%s',
            $2::text, d.schema_clause, permission.privilege_type, d.object_kind,
            CASE WHEN permission.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.quote_ident(grantee.rolname) END,
            CASE WHEN permission.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END)
    FROM defaults d
    CROSS JOIN LATERAL pg_catalog.aclexplode(d.defaclacl) permission
    LEFT JOIN pg_catalog.pg_roles grantee ON grantee.oid = permission.grantee
    WHERE d.object_kind IS NOT NULL AND permission.grantee <> d.defaclrole
        AND (permission.grantee = 0 OR grantee.rolname !~ '^temps_project_[a-f0-9]{32}$')
)
SELECT command FROM commands ORDER BY placement, command;
