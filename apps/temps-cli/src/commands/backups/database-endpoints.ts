// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps backups database ...`: back up, restore and download one project's
 * own database on a server it may share with other projects. Each command maps
 * onto one `/projects/{project_id}/databases` operation.
 */

import type { Command } from 'commander'
import {
  createDatabaseBackup,
  createDatabaseBackupSchedule,
  deleteDatabaseBackup,
  deleteDatabaseBackupSchedule,
  downloadDatabaseBackup,
  getDatabaseBackup,
  getDatabaseRestore,
  listDatabaseBackupSchedules,
  listDatabaseBackups,
  listDatabaseRestores,
  listProjectDatabases,
  restoreDatabaseBackup,
  updateDatabaseBackupSchedule,
} from '../../api/sdk.gen.js'
import { endpoint, subgroup, topGroup } from '../../lib/endpoint.js'

const PAGE = {
  page: { kind: 'int', help: "Page number (1-based)" },
  page_size: { kind: 'int', help: "Rows per page, 1 to 100 (default 20)" },
} as const

export function registerDatabaseBackupEndpoints(program: Command): void {
  const backups = topGroup(program, 'backups', "backups")
  const group = subgroup(
    backups,
    'database',
    "Back up, restore and download one project's own database on a shared server",
  )

  endpoint(group, listProjectDatabases, {
    name: "list",
    description: "List the project's databases and whether backup storage is configured",
    path: { project_id: 'project' },
  })

  endpoint(group, listDatabaseBackups, {
    name: "backups",
    description: "List the project's database dumps, newest first",
    path: { project_id: 'project' },
    query: {
      service_id: { kind: 'int', help: "Only dumps of databases on this service" },
      database: { kind: 'string', help: "Only this database's dumps" },
      ...PAGE,
    },
  })

  endpoint(group, createDatabaseBackup, {
    name: "backup",
    description: "Back up one of the project's databases now",
    path: { project_id: 'project' },
    body: {
      service_id: { kind: 'int!', help: "The database server (external service) the database is on" },
      database: { kind: 'string!', help: "The database to back up, as listed by `temps backups database list`" },
    },
  })

  endpoint(group, getDatabaseBackup, {
    name: "show",
    description: "Show one database dump",
    path: { project_id: 'project', backup_id: 'int' },
  })

  endpoint(group, deleteDatabaseBackup, {
    name: "delete",
    description: "Delete a database dump and its stored file",
    path: { project_id: 'project', backup_id: 'int' },
    confirm: "This will delete the database dump and its stored file.",
  })

  endpoint(group, downloadDatabaseBackup, {
    name: "download",
    description: "Download a database dump (pg_restore custom format, or gzipped SQL for MariaDB/MySQL)",
    path: { project_id: 'project', backup_id: 'int' },
    output: 'bytes',
  })

  endpoint(group, restoreDatabaseBackup, {
    name: "restore",
    description: "Restore a dump into a new database on the same server (replacing one only with --overwrite)",
    path: { project_id: 'project', backup_id: 'int' },
    body: {
      target_database: { kind: 'string', help: "Database to restore into; default '<database>_restored_<timestamp>'" },
      overwrite: { kind: 'bool', help: "Replace the target if it exists (only the project's own, unshared database)" },
    },
  })

  endpoint(group, listDatabaseRestores, {
    name: "restores",
    description: "List the project's database restores, newest first",
    path: { project_id: 'project' },
    query: { ...PAGE },
  })

  endpoint(group, getDatabaseRestore, {
    name: "restore-status",
    description: "Show one database restore",
    path: { project_id: 'project', restore_id: 'int' },
  })

  endpoint(group, listDatabaseBackupSchedules, {
    name: "schedules list",
    description: "List the schedules that back up the project's databases",
    path: { project_id: 'project' },
    query: { ...PAGE },
  })

  endpoint(group, createDatabaseBackupSchedule, {
    name: "schedules create",
    description: "Back up one of the project's databases on a schedule",
    path: { project_id: 'project' },
    body: {
      service_id: { kind: 'int!', help: "The database server (external service) the database is on" },
      database: { kind: 'string!', help: "The database to back up" },
      cron_expression: { kind: 'string!', help: "Cron with a leading seconds field, at most hourly, e.g. '0 0 3 * * *'" },
      retention_days: { kind: 'int!', help: "Days to keep each dump (1 to 3650)" },
      enabled: { kind: 'bool', help: "Start enabled (default true)" },
    },
  })

  endpoint(group, updateDatabaseBackupSchedule, {
    name: "schedules update",
    description: "Change a database backup schedule",
    path: { project_id: 'project', schedule_id: 'int' },
    body: {
      cron_expression: { kind: 'string', help: "New cron expression (leading seconds field, at most hourly)" },
      retention_days: { kind: 'int', help: "New retention in days (1 to 3650)" },
      enabled: { kind: 'bool', help: "Enable or disable the schedule" },
    },
  })

  endpoint(group, deleteDatabaseBackupSchedule, {
    name: "schedules delete",
    description: "Stop backing up a database on a schedule (its dumps are kept until they expire)",
    path: { project_id: 'project', schedule_id: 'int' },
    confirm: "This will delete the database backup schedule.",
  })
}
