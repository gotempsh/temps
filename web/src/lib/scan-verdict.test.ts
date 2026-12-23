// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { fmtDateTime } from '@temps-sdk/ds'
import {
  scanCompletedToast,
  scanDatabaseFacts,
  scanVerdict,
  staleDatabaseLine,
  staleDatabaseReason,
  type ScanSummary,
} from './scan-verdict'

const PUBLISHED = '2026-12-20T08:00:00Z'
const REASON = 'failed to download vulnerability DB: timeout'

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

  test('a scan that did not complete has no database verdict', () => {
    const failed = scan({ status: 'failed', database_refresh_error: REASON })
    expect(scanVerdict(failed)).toEqual({ tone: 'error', label: 'Scan failed' })
    expect(staleDatabaseReason(failed)).toBeUndefined()
    expect(scanVerdict(scan({ status: 'running' })).tone).toBe('running')
  })
})

describe('staleDatabaseLine', () => {
  test('names the date of the database that was used', () => {
    expect(
      staleDatabaseLine(
        scan({ database_updated_at: PUBLISHED, database_refresh_error: REASON })
      )
    ).toBe(
      `Scanned with the database published ${fmtDateTime(PUBLISHED)}. It could not be refreshed, so newer advisories are missing.`
    )
  })

  test('still says so when the date is not known', () => {
    expect(staleDatabaseLine(scan({ database_refresh_error: REASON }))).toBe(
      'Scanned with an older database. It could not be refreshed, so newer advisories are missing.'
    )
  })
})

describe('scanDatabaseFacts', () => {
  test('gives the date of the database when the scan knows it', () => {
    expect(scanDatabaseFacts(scan({ database_updated_at: PUBLISHED }))).toEqual(
      [{ label: 'Database', value: fmtDateTime(PUBLISHED) }]
    )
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
})
