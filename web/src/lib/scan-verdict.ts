// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { fmtDateTime, type StatusTone } from '@temps-sdk/ds'

/** What a verdict needs from a scan; `ScanResponse` has all of it. */
export interface ScanSummary {
  status: string
  critical_count: number
  high_count: number
  medium_count: number
  low_count: number
  database_updated_at?: string | null
  database_refresh_error?: string | null
}

/** What the scan counts as found. Findings of unknown severity are not. */
export function scanFindingsTotal(scan: ScanSummary): number {
  return (
    scan.critical_count + scan.high_count + scan.medium_count + scan.low_count
  )
}

/**
 * Why the vulnerability database could not be refreshed, for a completed scan
 * that ran with the one it already had. Such a scan misses the advisories
 * published since, so it is never shown as plainly clean.
 */
export function staleDatabaseReason(scan: ScanSummary): string | undefined {
  if (scan.status !== 'completed') return undefined
  return scan.database_refresh_error || undefined
}

/** The one line shown for a scan that ran with a database it could not refresh. */
export function staleDatabaseLine(scan: ScanSummary): string {
  const database = scan.database_updated_at
    ? `the database published ${fmtDateTime(scan.database_updated_at)}`
    : 'an older database'
  return `Scanned with ${database}. It could not be refreshed, so newer advisories are missing.`
}

/**
 * The scan detail's fact about the database the scan used: when it was
 * published. Nothing when the scan does not know.
 */
export function scanDatabaseFacts(
  scan: ScanSummary
): { label: string; value: string }[] {
  return scan.database_updated_at
    ? [{ label: 'Database', value: fmtDateTime(scan.database_updated_at) }]
    : []
}

/** The badge wording for a completed scan with no findings and an old database. */
export const STALE_DATABASE_LABEL = 'Outdated database'

export function scanVerdict(scan: ScanSummary): {
  tone: StatusTone
  label: string
} {
  if (scan.status === 'running' || scan.status === 'pending') {
    return { tone: 'running', label: 'Scanning…' }
  }
  if (scan.status === 'failed') {
    return { tone: 'error', label: 'Scan failed' }
  }
  const total = scanFindingsTotal(scan)
  if (total === 0) {
    return staleDatabaseReason(scan)
      ? { tone: 'warn', label: STALE_DATABASE_LABEL }
      : { tone: 'ok', label: 'Clean' }
  }
  if (scan.critical_count > 0 || scan.high_count > 0) {
    return { tone: 'error', label: `${total} vulnerabilities found` }
  }
  return { tone: 'warn', label: `${total} vulnerabilities found` }
}

/** What to announce when scan `id` has just completed. */
export function scanCompletedToast(scan: ScanSummary & { id: number }): {
  tone: 'success' | 'warning'
  title: string
  description?: string
} {
  const total = scanFindingsTotal(scan)
  const stale = staleDatabaseReason(scan) ? staleDatabaseLine(scan) : undefined
  if (total > 0) {
    const counts = `${scan.critical_count} critical, ${scan.high_count} high, ${scan.medium_count} medium, ${scan.low_count} low`
    return {
      tone: 'warning',
      title: `Scan #${scan.id} completed with ${total} vulnerabilities found`,
      description: stale ? `${counts}. ${stale}` : counts,
    }
  }
  if (stale) {
    return {
      tone: 'warning',
      title: `Scan #${scan.id} found no vulnerabilities with an outdated database`,
      description: stale,
    }
  }
  return {
    tone: 'success',
    title: `Scan #${scan.id} completed with no vulnerabilities found`,
  }
}
