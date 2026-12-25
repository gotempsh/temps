// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { fmtDateTime } from '@temps-sdk/ds'
import {
  scanCompletedToast,
  scanDatabaseFacts,
  scanFindingsTotal,
  scanVerdict,
  staleDatabaseLine,
  staleDatabaseReason,
  staleDatabaseTitle,
  type ScanSummary,
} from './scan-verdict'

const PUBLISHED = '2026-12-20T08:00:00Z'
const INDEX_PUBLISHED = '2026-10-02T00:21:07Z'
const REASON = 'failed to download vulnerability DB: timeout'
const JAVA_REASON = 'failed to download Java DB: timeout'

function scan(overrides: Partial<ScanSummary> = {}): ScanSummary & {
  id: number
} {
  return {
    id: 12,
    status: 'completed',
    critical_count: 0,
    high_count: 0,
    medium_count: 0,
    low_count: 0,
    unknown_count: 0,
    ...overrides,
  }
}

describe('scanVerdict', () => {
  test('a scan with no findings and a refreshed database is clean', () => {
    expect(scanVerdict(scan())).toEqual({ tone: 'ok', label: 'Clean' })
    expect(scanVerdict(scan({ database_updated_at: PUBLISHED }))).toEqual({
      tone: 'ok',
      label: 'Clean',
    })
  })

  test('a scan with no findings and a database that could not be refreshed is not clean', () => {
    const verdict = scanVerdict(scan({ database_refresh_error: REASON }))
    expect(verdict).toEqual({ tone: 'warn', label: 'Outdated database' })
  })

  test('findings keep their verdict whatever the database', () => {
    expect(
      scanVerdict(scan({ high_count: 2, database_refresh_error: REASON }))
    ).toEqual({ tone: 'error', label: '2 vulnerabilities found' })
    expect(scanVerdict(scan({ low_count: 1 }))).toEqual({
      tone: 'warn',
      label: '1 vulnerabilities found',
    })
  })

  test('a finding of unknown severity is a finding', () => {
    const unrated = scan({ unknown_count: 1 })
    expect(scanFindingsTotal(unrated)).toBe(1)
    expect(scanVerdict(unrated)).toEqual({
      tone: 'warn',
      label: '1 vulnerabilities found',
    })
    // Least of all with a database that could not be refreshed: such a scan
    // must not read as one that found nothing.
    expect(
      scanVerdict(scan({ unknown_count: 1, database_refresh_error: REASON }))
    ).toEqual({ tone: 'warn', label: '1 vulnerabilities found' })
    expect(scanFindingsTotal(scan({ high_count: 2, unknown_count: 3 }))).toBe(5)
  })

  test('a scan that did not complete has no database verdict', () => {
    const failed = scan({ status: 'failed', database_refresh_error: REASON })
    expect(scanVerdict(failed)).toEqual({ tone: 'error', label: 'Scan failed' })
    expect(staleDatabaseReason(failed)).toBeUndefined()
    expect(scanVerdict(scan({ status: 'running' })).tone).toBe('running')
  })
})

describe('staleDatabaseLine', () => {
  test('names the date of the vulnerability database that was used', () => {
    expect(
      staleDatabaseLine(
        scan({
          database_updated_at: PUBLISHED,
          database_refresh_error: REASON,
          stale_database: 'vulnerability',
        })
      )
    ).toBe(
      `Scanned with the vulnerability database published ${fmtDateTime(PUBLISHED)}. It could not be refreshed, so newer advisories are missing.`
    )
  })

  test('still says so when the date is not known', () => {
    expect(
      staleDatabaseLine(
        scan({
          database_refresh_error: REASON,
          stale_database: 'vulnerability',
        })
      )
    ).toBe(
      'Scanned with an older vulnerability database. It could not be refreshed, so newer advisories are missing.'
    )
  })

  test('dates an old Java index, never with the date of the refreshed database', () => {
    const stale = scan({
      database_updated_at: PUBLISHED,
      java_database_updated_at: INDEX_PUBLISHED,
      database_refresh_error: JAVA_REASON,
      stale_database: 'java',
    })
    const line = staleDatabaseLine(stale)
    expect(line).toBe(
      `Scanned with the Java index published ${fmtDateTime(INDEX_PUBLISHED)}. It could not be refreshed, so newer Java libraries may not be recognised.`
    )
    expect(line).not.toContain(fmtDateTime(PUBLISHED))
    expect(line).not.toContain('advisories')
    expect(staleDatabaseTitle(stale)).toBe('Outdated Java index')

    const undated = staleDatabaseLine({
      ...stale,
      java_database_updated_at: null,
    })
    expect(undated).toContain('an older Java index')
    expect(undated).not.toContain(fmtDateTime(PUBLISHED))
  })

  test('names and dates both when neither could be refreshed', () => {
    const stale = scan({
      database_updated_at: PUBLISHED,
      java_database_updated_at: INDEX_PUBLISHED,
      database_refresh_error: `${REASON}; ${JAVA_REASON}`,
      stale_database: 'both',
    })
    expect(staleDatabaseLine(stale)).toBe(
      `Scanned with the vulnerability database published ${fmtDateTime(PUBLISHED)} and the Java index published ${fmtDateTime(INDEX_PUBLISHED)}. Neither could be refreshed, so newer advisories are missing and newer Java libraries may not be recognised.`
    )
    expect(staleDatabaseTitle(stale)).toBe('Outdated databases')
    expect(
      staleDatabaseLine({ ...stale, java_database_updated_at: null })
    ).toContain(
      `the vulnerability database published ${fmtDateTime(PUBLISHED)} and an older Java index`
    )
  })

  test('gives no date when the scan does not say which database is old', () => {
    const stale = scan({
      database_updated_at: PUBLISHED,
      database_refresh_error: REASON,
    })
    expect(staleDatabaseLine(stale)).toBe(
      'Scanned with a database that could not be refreshed, so what was added to it since is missing.'
    )
    expect(staleDatabaseTitle(stale)).toBe('Outdated database')
    expect(
      staleDatabaseTitle({ ...stale, stale_database: 'vulnerability' })
    ).toBe('Outdated vulnerability database')
  })
})

describe('scanDatabaseFacts', () => {
  test('gives the date of the database when the scan knows it', () => {
    expect(scanDatabaseFacts(scan({ database_updated_at: PUBLISHED }))).toEqual(
      [{ label: 'Database', value: fmtDateTime(PUBLISHED) }]
    )
  })

  // The detail page has five facts of its own, and its grid holds six.
  test('stays one fact for a scan that also dates its Java index', () => {
    const stale = scan({
      database_updated_at: PUBLISHED,
      java_database_updated_at: INDEX_PUBLISHED,
      database_refresh_error: REASON,
      stale_database: 'java',
    })
    expect(scanDatabaseFacts(stale)).toEqual([
      { label: 'Database', value: fmtDateTime(PUBLISHED) },
    ])
    expect(staleDatabaseLine(stale)).toContain(fmtDateTime(INDEX_PUBLISHED))
  })

  test('gives nothing for a scan that does not know', () => {
    expect(scanDatabaseFacts(scan())).toEqual([])
    expect(scanDatabaseFacts(scan({ database_updated_at: null }))).toEqual([])
  })
})

describe('scanCompletedToast', () => {
  test('announces a clean scan as a success', () => {
    expect(scanCompletedToast(scan())).toEqual({
      tone: 'success',
      title: 'Scan #12 completed with no vulnerabilities found',
    })
  })

  test('warns when nothing was found with an outdated database', () => {
    const stale = scan({
      database_updated_at: PUBLISHED,
      database_refresh_error: REASON,
      stale_database: 'vulnerability',
    })
    expect(scanCompletedToast(stale)).toEqual({
      tone: 'warning',
      title: 'Scan #12 found no vulnerabilities with an outdated database',
      description: staleDatabaseLine(stale),
    })
  })

  test('adds the database to the counts of a scan with findings', () => {
    const stale = scan({ critical_count: 1, database_refresh_error: REASON })
    const toast = scanCompletedToast(stale)
    expect(toast.tone).toBe('warning')
    expect(toast.description).toBe(
      `1 critical, 0 high, 0 medium, 0 low. ${staleDatabaseLine(stale)}`
    )
    expect(scanCompletedToast(scan({ critical_count: 1 })).description).toBe(
      '1 critical, 0 high, 0 medium, 0 low'
    )
  })

  test('never says nothing was found when the findings are of unknown severity', () => {
    const stale = scan({ unknown_count: 1, database_refresh_error: REASON })
    const toast = scanCompletedToast(stale)
    expect(toast.title).toBe('Scan #12 completed with 1 vulnerabilities found')
    expect(toast.title).not.toContain('no vulnerabilities')
    expect(toast.description).toBe(
      `0 critical, 0 high, 0 medium, 0 low, 1 unknown. ${staleDatabaseLine(stale)}`
    )
    expect(scanCompletedToast(scan({ unknown_count: 2 }))).toEqual({
      tone: 'warning',
      title: 'Scan #12 completed with 2 vulnerabilities found',
      description: '0 critical, 0 high, 0 medium, 0 low, 2 unknown',
    })
  })
})
