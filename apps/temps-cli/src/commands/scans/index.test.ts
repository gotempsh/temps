// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import { formatDate, formatRelativeTime } from '../../ui/output.js'
import { DATABASE_NOT_REFRESHED, scanDatabaseCell, scanDatabaseFacts, scanStatusColor, severityColor, truncate } from './index.js'

describe('scanStatusColor', () => {
  test('maps known statuses to their badge text', () => {
    expect(scanStatusColor('completed')).toBe('● success')
    expect(scanStatusColor('running')).toBe('● running')
    expect(scanStatusColor('in_progress')).toBe('● running')
    expect(scanStatusColor('pending')).toBe('● pending')
    expect(scanStatusColor('queued')).toBe('● pending')
    expect(scanStatusColor('failed')).toBe('● failed')
    expect(scanStatusColor('error')).toBe('● failed')
  })

  test('matching is case-insensitive', () => {
    expect(scanStatusColor('COMPLETED')).toBe('● success')
    expect(scanStatusColor('Failed')).toBe('● failed')
  })

  test('an unrecognized status is returned verbatim, not badged', () => {
    // Falls through the switch on the lowercased value but returns the
    // original (un-lowercased) string, so callers see exactly what the
    // server sent rather than a normalized/badged version.
    expect(scanStatusColor('Weird')).toBe('Weird')
  })
})

describe('the database a scan used', () => {
  const published = '2026-12-20T08:00:00Z'
  const reason = 'failed to download vulnerability DB: timeout'

  test('a completed scan that could not refresh its database is marked in tables', () => {
    expect(scanDatabaseCell({ status: 'completed', database_updated_at: published, database_refresh_error: reason }))
      .toBe(DATABASE_NOT_REFRESHED)
    expect(scanDatabaseCell({ status: 'completed', database_refresh_error: reason })).toBe(DATABASE_NOT_REFRESHED)
  })

  test('a scan with a refreshed database shows how old that database is', () => {
    expect(scanDatabaseCell({ status: 'completed', database_updated_at: published }))
      .toBe(formatRelativeTime(published))
  })

  test('a scan that knows nothing about its database shows a dash', () => {
    expect(scanDatabaseCell({ status: 'completed' })).toBe('-')
    expect(scanDatabaseCell({ status: 'completed', database_updated_at: null, database_refresh_error: null })).toBe('-')
    expect(scanDatabaseFacts({ status: 'completed' })).toEqual([])
  })

  test('details give the date, and warn with the reason when the refresh failed', () => {
    expect(scanDatabaseFacts({ status: 'completed', database_updated_at: published })).toEqual([
      ['Database Published', formatDate(published), false],
    ])
    expect(scanDatabaseFacts({ status: 'completed', database_updated_at: published, database_refresh_error: reason })).toEqual([
      ['Database Published', formatDate(published), false],
      ['Database Refresh', `failed, so newer advisories are missing: ${reason}`, true],
    ])
  })

  test('a failed scan is not described as one that ran with an old database', () => {
    expect(scanDatabaseCell({ status: 'failed', database_refresh_error: reason })).toBe('-')
    expect(scanDatabaseFacts({ status: 'failed', database_refresh_error: reason })).toEqual([])
  })
})

describe('severityColor', () => {
  test('maps known severities through to the colorizer, preserving original casing', () => {
    // The switch matches on severity.toUpperCase(), but the colorizer is
    // called with the original `severity` argument — so casing from the API
    // response passes through unchanged even though matching is
    // case-insensitive.
    expect(severityColor('CRITICAL')).toBe('CRITICAL')
    expect(severityColor('critical')).toBe('critical')
    expect(severityColor('HIGH')).toBe('HIGH')
    expect(severityColor('MEDIUM')).toBe('MEDIUM')
    expect(severityColor('LOW')).toBe('LOW')
  })

  test('an unrecognized severity is returned unchanged', () => {
    expect(severityColor('UNKNOWN')).toBe('UNKNOWN')
  })
})

describe('truncate', () => {
  test('leaves strings at or under the limit intact', () => {
    expect(truncate('short', 40)).toBe('short')
    expect(truncate('exactly8', 8)).toBe('exactly8')
  })

  test('truncates longer strings and appends an ellipsis within maxLength', () => {
    const out = truncate('x'.repeat(20), 10)
    expect(out).toBe('xxxxxxx...')
    expect(out.length).toBe(10)
  })
})
