-- SPDX-FileCopyrightText: 2024-2026 Temps Contributors
-- SPDX-License-Identifier: MIT OR Apache-2.0

-- Only objects in the connected database are considered. REASSIGN OWNED
-- would also change every shared object owned by the service administrator.
-- PostgreSQL omits shared dependency rows for the bootstrap administrator.
-- Read ownership from the object catalogs so it works for that role too.
WITH catalogs (classid, objid, owner) AS (
    SELECT 'pg_catalog.pg_class'::regclass, oid, relowner FROM pg_catalog.pg_class
        WHERE relkind IN ('r', 'p', 'f', 'm', 'v', 'S')
    UNION ALL SELECT 'pg_catalog.pg_proc'::regclass, oid, proowner FROM pg_catalog.pg_proc
    UNION ALL SELECT 'pg_catalog.pg_namespace'::regclass, oid, nspowner FROM pg_catalog.pg_namespace
    UNION ALL SELECT 'pg_catalog.pg_type'::regclass, oid, typowner FROM pg_catalog.pg_type
        WHERE typtype IN ('d', 'e', 'r') OR
            (typtype = 'c' AND typrelid IN (SELECT oid FROM pg_catalog.pg_class WHERE relkind = 'c'))
    UNION ALL SELECT 'pg_catalog.pg_collation'::regclass, oid, collowner FROM pg_catalog.pg_collation
    UNION ALL SELECT 'pg_catalog.pg_conversion'::regclass, oid, conowner FROM pg_catalog.pg_conversion
    UNION ALL SELECT 'pg_catalog.pg_ts_config'::regclass, oid, cfgowner FROM pg_catalog.pg_ts_config
    UNION ALL SELECT 'pg_catalog.pg_ts_dict'::regclass, oid, dictowner FROM pg_catalog.pg_ts_dict
    UNION ALL SELECT 'pg_catalog.pg_publication'::regclass, oid, pubowner FROM pg_catalog.pg_publication
    UNION ALL SELECT 'pg_catalog.pg_largeobject_metadata'::regclass, oid, lomowner
        FROM pg_catalog.pg_largeobject_metadata
), owned AS (
    SELECT d.classid, d.objid, obj.type, obj.identity
    FROM catalogs d
    CROSS JOIN LATERAL pg_catalog.pg_identify_object(d.classid, d.objid, 0) obj
    WHERE d.owner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = $1)
      AND (obj.schema IS NULL OR obj.schema !~ '^(pg_|information_schema$)')
      AND NOT EXISTS (
          SELECT 1 FROM pg_catalog.pg_depend extension
          WHERE extension.classid = d.classid AND extension.objid = d.objid
            AND extension.objsubid = 0 AND extension.deptype = 'e'
      )
)
SELECT type, identity,
       CASE
           WHEN type IN ('table', 'view', 'materialized view', 'foreign table',
                         'sequence', 'schema', 'function', 'aggregate', 'procedure',
                         'type', 'domain', 'collation', 'conversion',
                         'text search configuration', 'text search dictionary',
                         'large object', 'publication')
               THEN pg_catalog.format('ALTER %s %s OWNER TO %I', upper(type), identity, $2::text)
       END AS command
FROM owned
WHERE NOT (type = 'schema' AND identity ~ '^(pg_|information_schema$)')
  AND NOT (
      type = 'sequence' AND EXISTS (
          SELECT 1 FROM pg_catalog.pg_depend owned_sequence
          WHERE owned_sequence.classid = owned.classid
            AND owned_sequence.objid = owned.objid
            AND owned_sequence.refclassid = 'pg_catalog.pg_class'::regclass
            AND owned_sequence.refobjsubid > 0
            AND owned_sequence.deptype IN ('a', 'i')
      )
  )
ORDER BY CASE type WHEN 'schema' THEN 0 WHEN 'table' THEN 1 ELSE 2 END, identity;
