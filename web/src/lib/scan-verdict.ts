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
  unknown_count: number
  database_updated_at?: string | null
  database_refresh_error?: string | null
  stale_database?: 'vulnerability' | 'java' | 'both' | null
  java_database_updated_at?: string | null
}

/**
 * How many findings the scan has, of every severity. One the scanner could
 * not rate is still a finding: a scan that has only those found something.
 */
export function scanFindingsTotal(scan: ScanSummary): number {
  return (
    scan.critical_count +
    scan.high_count +
    scan.medium_count +
    scan.low_count +
    scan.unknown_count
  )
}

/** The scan's counts by severity, as one line. Unrated ones only if any. */
export function scanCountsLine(scan: ScanSummary): string {
  const counts = `${scan.critical_count} critical, ${scan.high_count} high, ${scan.medium_count} medium, ${scan.low_count} low`
  return scan.unknown_count > 0
    ? `${counts}, ${scan.unknown_count} unknown`
    : counts
}

/**
 * Why a database of the scanner could not be refreshed, for a completed scan
 * that ran with the one it already had. Such a scan misses what was added to
 * that database since, so it is never shown as plainly clean.
 */
export function staleDatabaseReason(scan: ScanSummary): string | undefined {
  if (scan.status !== 'completed') return undefined
  return scan.database_refresh_error || undefined
}

/**
 * The one line shown for a scan that ran with a database it could not
 * refresh. The scanner keeps two, each with its own date: the date given is
 * that of the one that is old, both when neither could be refreshed, and none
 * when the scan does not say which.
 */
export function staleDatabaseLine(scan: ScanSummary): string {
  const index = scan.java_database_updated_at
    ? `the Java index published ${fmtDateTime(scan.java_database_updated_at)}`
    : 'an older Java index'
  const database = scan.database_updated_at
    ? `the vulnerability database published ${fmtDateTime(scan.database_updated_at)}`
    : 'an older vulnerability database'
  if (scan.stale_database === 'both') {
    return `Scanned with ${database} and ${index}. Neither could be refreshed, so newer advisories are missing and newer Java libraries may not be recognised.`
  }
  if (scan.stale_database === 'java') {
    return `Scanned with ${index}. It could not be refreshed, so newer Java libraries may not be recognised.`
  }
  if (scan.stale_database === 'vulnerability') {
    return `Scanned with ${database}. It could not be refreshed, so newer advisories are missing.`
  }
  return 'Scanned with a database that could not be refreshed, so what was added to it since is missing.'
}

/** What the notice of such a scan is headed with when it has findings. */
export function staleDatabaseTitle(scan: ScanSummary): string {
  if (scan.stale_database === 'both') return 'Outdated databases'
  if (scan.stale_database === 'java') return 'Outdated Java index'
  if (scan.stale_database === 'vulnerability') {
    return 'Outdated vulnerability database'
  }
  return 'Outdated database'
}

/**
 * The scan detail's fact about the database the scan used: when it was
 * published, and nothing when the scan does not know. One fact at most, for a
 * grid that holds six. The date of the Java index is known only for a scan
 * that could not refresh it, and the notice of such a scan gives it.
 */
export function scanDatabaseFacts(
  scan: ScanSummary
): { label: string; value: string }[] {
  if (!scan.database_updated_at) return []
  return [{ label: 'Database', value: fmtDateTime(scan.database_updated_at) }]
}

/** The badge wording for a completed scan with no findings and an old database. */
export const STALE_DATABASE_LABEL = 'Outdated database'

/** The same where there is little room, as beside the name of a tab. */
export const STALE_DATABASE_SHORT_LABEL = 'Outdated'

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
    const counts = scanCountsLine(scan)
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
