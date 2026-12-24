// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, test, expect, describe, spyOn } from 'bun:test'
import { Command } from 'commander'
import { formatDate, formatRelativeTime } from '../../ui/output.js'
import type { ScanResponse } from '../../api/types.gen.js'
import {
  DATABASE_NOT_REFRESHED,
  DATABASES_NOT_REFRESHED,
  JAVA_INDEX_NOT_REFRESHED,
  registerScansCommands,
  scanDatabaseCell,
  scanDatabaseFacts,
  scanStatusColor,
  severityColor,
  truncate,
} from './index.js'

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
    expect(scanDatabaseFacts({
      status: 'completed',
      database_updated_at: published,
      database_refresh_error: reason,
      stale_database: 'vulnerability',
    })).toEqual([
      ['Database Published', formatDate(published), false],
      ['Database Refresh', `failed, so newer advisories are missing: ${reason}`, true],
    ])
  })

  test('an old Java index is reported as such, with its own date', () => {
    const indexPublished = '2026-10-02T00:21:07Z'
    const javaReason = 'failed to download Java DB: timeout'
    const scan = {
      status: 'completed',
      database_updated_at: published,
      java_database_updated_at: indexPublished,
      database_refresh_error: javaReason,
      stale_database: 'java' as const,
    }
    expect(scanDatabaseCell(scan)).toBe(JAVA_INDEX_NOT_REFRESHED)
    const facts = scanDatabaseFacts(scan)
    expect(facts).toEqual([
      ['Database Published', formatDate(published), false],
      ['Java Index Published', formatDate(indexPublished), false],
      ['Java Index Refresh', `failed, so newer Java libraries may not be recognised: ${javaReason}`, true],
    ])
    // The vulnerability database was refreshed: nothing says its advisories are missing.
    expect(facts.flat().join(' ')).not.toContain('advisories')
  })

  test('two old databases are reported together, each with its own date', () => {
    const indexPublished = '2026-10-02T00:21:07Z'
    const both = `${reason}; failed to download Java DB: timeout`
    const scan = {
      status: 'completed',
      database_updated_at: published,
      java_database_updated_at: indexPublished,
      database_refresh_error: both,
      stale_database: 'both' as const,
    }
    expect(scanDatabaseCell(scan)).toBe(DATABASES_NOT_REFRESHED)
    expect(scanDatabaseFacts(scan)).toEqual([
      ['Database Published', formatDate(published), false],
      ['Java Index Published', formatDate(indexPublished), false],
      [
        'Database Refresh',
        `failed for the vulnerability database and the Java index, so newer advisories are missing and newer Java libraries may not be recognised: ${both}`,
        true,
      ],
    ])
  })

  test('a scan that does not say which database is old claims nothing about advisories', () => {
    const scan = { status: 'completed', database_updated_at: published, database_refresh_error: reason }
    expect(scanDatabaseCell(scan)).toBe(DATABASE_NOT_REFRESHED)
    expect(scanDatabaseFacts(scan)[1]).toEqual([
      'Database Refresh',
      `failed, so what was added since is missing: ${reason}`,
      true,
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

/**
 * Drives `temps scans list` against a stubbed `fetch` that answers as the
 * server does: one page, `{data, total, page, page_size}`, never a bare array.
 */
describe('scans list', () => {
  const realFetch = globalThis.fetch
  const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
  const spies: { mockRestore: () => void }[] = []
  let printed: string[] = []
  let requests: URL[] = []
  let page: { data: ScanResponse[]; total: number; page: number; page_size: number }

  function scan(overrides: Partial<ScanResponse> = {}): ScanResponse {
    return {
      id: 12,
      project_id: 7,
      scanner_type: 'trivy',
      status: 'completed',
      total_count: 0,
      critical_count: 0,
      high_count: 0,
      medium_count: 0,
      low_count: 0,
      unknown_count: 0,
      started_at: '2026-12-21T10:00:00Z',
      completed_at: '2026-12-21T10:02:00Z',
      created_at: '2026-12-21T10:00:00Z',
      updated_at: '2026-12-21T10:02:00Z',
      ...overrides,
    }
  }

  beforeEach(() => {
    printed = []
    requests = []
    page = { data: [], total: 0, page: 1, page_size: 20 }
    process.env.TEMPS_TOKEN = 'tk_test'
    process.env.TEMPS_API_URL = 'http://temps.test'
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = new URL(new Request(input, init).url)
      requests.push(url)
      return url.pathname.endsWith('/projects/7/vulnerability-scans')
        ? Response.json(page)
        : new Response('no route', { status: 599 })
    }) as typeof fetch
    const capture = (...args: unknown[]) => {
      printed.push(args.map(String).join(' '))
    }
    spies.push(spyOn(console, 'log').mockImplementation(capture))
    spies.push(spyOn(console, 'warn').mockImplementation(capture))
    spies.push(spyOn(console, 'error').mockImplementation(capture))
  })

  afterEach(() => {
    globalThis.fetch = realFetch
    for (const spy of spies.splice(0)) spy.mockRestore()
    if (savedEnv.token === undefined) delete process.env.TEMPS_TOKEN
    else process.env.TEMPS_TOKEN = savedEnv.token
    if (savedEnv.url === undefined) delete process.env.TEMPS_API_URL
    else process.env.TEMPS_API_URL = savedEnv.url
  })

  async function list(...argv: string[]): Promise<string> {
    const program = new Command()
    program.exitOverride()
    registerScansCommands(program)
    await program.parseAsync(['scans', 'list', '--project-id', '7', ...argv], { from: 'user' })
    return printed.join('\n')
  }

  /**
   * The row of scan `id`, as its cells. A terminal with colours gets the
   * column separators and the warnings wrapped in colour codes, which are not
   * part of what a cell says.
   */
  function row(output: string, id: number): string[] {
    const plain = output.replace(new RegExp(`${String.fromCharCode(27)}\\[[0-9;]*m`, 'g'), '')
    const line = plain.split('\n').find((candidate) => candidate.trim().startsWith(`${id} `))
    expect(line).toBeDefined()
    return line!.split('│').map((cell) => cell.trim())
  }

  test('prints the scans of the page, each with the state of its database', async () => {
    page = {
      data: [
        scan({ id: 12, database_refresh_error: 'timeout', stale_database: 'vulnerability' }),
        scan({ id: 13, database_refresh_error: 'timeout', stale_database: 'java' }),
        scan({ id: 15, database_refresh_error: 'timeout', stale_database: 'both' }),
        scan({ id: 14 }),
      ],
      total: 41,
      page: 1,
      page_size: 20,
    }
    const output = await list()
    expect(requests).toHaveLength(1)
    expect(output).toContain('Vulnerability Scans for Project 7 (41)')
    expect(output).toContain('Database')
    expect(row(output, 12)).toContain(DATABASE_NOT_REFRESHED)
    expect(row(output, 13)).toContain(JAVA_INDEX_NOT_REFRESHED)
    expect(row(output, 15)).toContain(DATABASES_NOT_REFRESHED)
    expect(row(output, 14)).not.toContain(DATABASE_NOT_REFRESHED)
  })

  test('an empty page is no scans, not an error', async () => {
    const output = await list()
    expect(output).toContain('No vulnerability scans found')
  })

  test('--json prints the page as the server sent it', async () => {
    page = { data: [scan({ id: 12 })], total: 1, page: 1, page_size: 20 }
    const parsed = JSON.parse(await list('--json'))
    expect(parsed.total).toBe(1)
    expect(parsed.data.map((entry: ScanResponse) => entry.id)).toEqual([12])
  })

  test('sends the page that was asked for', async () => {
    await list('--page', '3', '--page-size', '5')
    expect(requests[0]?.searchParams.get('page')).toBe('3')
    expect(requests[0]?.searchParams.get('page_size')).toBe('5')
  })
})
