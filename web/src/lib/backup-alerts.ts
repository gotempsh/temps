// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { listBackupAlerts as readBackupAlerts } from '@/api/client'
import { dataOrThrow } from './api-problem'

/**
 * Types and query options for the backup-alerts endpoint.
 */

/** A single open backup alert returned by the watcher. */
export interface BackupAlertResponse {
  id: number
  /** "overdue_schedule" or "stalled_job" */
  kind: 'overdue_schedule' | 'stalled_job'
  /** "warning" or "critical" */
  severity: 'warning' | 'critical'
  schedule_id: number | null
  /** Human-readable schedule name, populated when kind === "overdue_schedule" */
  schedule_name: string | null
  /** s3_source_id of the schedule — used to deep-link to the source detail page. */
  schedule_s3_source_id: number | null
  job_id: number | null
  /** Parent `backups.id` for stalled_job alerts. */
  backup_id: number | null
  /** s3_source_id of the parent backup — lets the UI link to the backup detail page. */
  backup_s3_source_id: number | null
  message: string
  /** RFC 3339 timestamp */
  opened_at: string
}

export interface BackupAlertListResponse {
  alerts: BackupAlertResponse[]
}

/**
 * Fetch all currently open (unresolved) backup alerts, newest first.
 *
 * Returns an empty list when everything is healthy. Alerts are auto-resolved
 * by the server-side watcher — no client-side dismiss is needed.
 */
export async function listBackupAlerts(): Promise<BackupAlertListResponse> {
  return (await dataOrThrow(
    readBackupAlerts(),
    'Could not load the backup alerts'
  )) as BackupAlertListResponse
}

/**
 * Returns TanStack Query `queryKey` + `queryFn` options for
 * `listBackupAlerts`, compatible with `useQuery`.
 *
 * Polls every 60 seconds so the banner disappears automatically once the
 * watcher resolves an alert (at most one watcher interval of lag).
 */
export function listBackupAlertsOptions() {
  return {
    queryKey: ['backup-alerts'] as const,
    queryFn: () => listBackupAlerts(),
    refetchInterval: 60_000,
  }
}

/**
 * Query options for the header's backup-alert poll. The alerts are
 * instance-wide and served to instance administrators only, so the poll is
 * disabled for every other role: it would be refused every minute.
 */
/**
 * Whether the top bar shows the backup alert bell: only while an alert is
 * open (or its list is). With every backup healthy there is nothing to say.
 */
export function backupAlertsShown(count: number, open: boolean): boolean {
  return count > 0 || open
}

export function backupAlertsQueryOptions(isInstanceAdmin: boolean) {
  return {
    ...listBackupAlertsOptions(),
    enabled: isInstanceAdmin,
  }
}
