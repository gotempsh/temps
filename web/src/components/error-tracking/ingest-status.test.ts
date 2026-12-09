// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ErrorIngestStatus } from '@/api/client'
import {
  backlogTrend,
  bannerMessage,
  forwardingRowState,
  benchCommand,
  ingestPollMs,
  ingestVerdict,
  rateLimitedLine,
  refusalRows,
} from './ingest-status'

const MiB = 1024 * 1024

const ingestStatus = (
  overrides: Partial<ErrorIngestStatus> = {}
): ErrorIngestStatus => ({
  accepted_events: 0,
  accepted_records: 0,
  database_available: true,
  dead_letter_dropped: 0,
  dead_lettered: 0,
  digested_segments: 0,
  disk_low: false,
  duplicate_events: 0,
  inflight_bytes: 0,
  rejected_disk_low: 0,
  rejected_saturated: 0,
  rejected_spool_full: 0,
  rejected_write_failed: 0,
  replayed_segments: 0,
  retried_events: 0,
  spool_bytes: 0,
  spool_max_bytes: 256 * MiB,
  torn_bytes: 0,
  written_events: 0,
  forwarding: {
    budget_bytes: 0,
    dropped: 0,
    dsns: 0,
    failed: 0,
    forwarded: 0,
    inflight_bytes: 0,
  },
  parse_budget_bytes: 0,
  parse_budget_refused_requests: 0,
  rate_limited_requests: 0,
  started_at: '2026-12-01T10:00:00Z',
  unknown_key_refused_requests: 0,
  ...overrides,
})

describe('ingestVerdict', () => {
  test('refusing beats a database outage, which beats a long backlog', () => {
    expect(
      ingestVerdict(
        ingestStatus({
          disk_low: true,
          database_available: false,
          spool_bytes: 256 * MiB,
        })
      )
    ).toEqual({ tone: 'error', label: 'Refusing events: disk is low' })
    expect(
      ingestVerdict(
        ingestStatus({ database_available: false, spool_bytes: 256 * MiB })
      )
    ).toEqual({ tone: 'error', label: 'Refusing events: backlog is full' })
    expect(
      ingestVerdict(
        ingestStatus({ database_available: false, spool_bytes: 200 * MiB })
      ).label
    ).toBe('Refusing events: database is unreachable')
    expect(ingestVerdict(ingestStatus({ spool_bytes: 200 * MiB }))).toEqual({
      tone: 'warn',
      label: 'Catching up',
    })
    expect(ingestVerdict(ingestStatus()).label).toBe('Accepting events')
  })

  test('polls faster while something is wrong', () => {
    expect(ingestPollMs(ingestStatus())).toBe(15_000)
    expect(ingestPollMs(ingestStatus({ disk_low: true }))).toBe(5_000)
    expect(ingestPollMs(undefined)).toBe(5_000)
  })
})

describe('backlogTrend', () => {
  test('says where the backlog is heading between two polls', () => {
    expect(backlogTrend(undefined, { bytes: 0, at: 1 })).toBeNull()
    expect(
      backlogTrend({ bytes: 4 * MiB, at: 0 }, { bytes: 2 * MiB, at: 60_000 })
    ).toBe('draining 2.00 MiB/min')
    expect(
      backlogTrend({ bytes: 0, at: 0 }, { bytes: 512 * 1024, at: 30_000 })
    ).toBe('growing 1.00 MiB/min')
    expect(backlogTrend({ bytes: 10, at: 0 }, { bytes: 20, at: 60_000 })).toBe(
      'steady'
    )
  })
})

describe('refusalRows', () => {
  test('nothing refused gives no rows', () => {
    expect(refusalRows(ingestStatus())).toEqual([])
  })

  test('only the reasons that happened, with what to do', () => {
    const rows = refusalRows(
      ingestStatus({
        rate_limited_requests: 12,
        parse_budget_refused_requests: 3,
        dead_lettered: 2,
        dead_letter_dropped: 1,
      })
    )
    expect(rows.map((row) => [row.reason, row.events])).toEqual([
      ['Rate limited (429)', 12],
      ['Busy, parse memory full (503)', 3],
      ['Dead-lettered', 2],
      ['Lost, dead-letter area full', 1],
    ])
    expect(rows[3].action).not.toContain('Kept')
    expect(rows[0].action).toBe(
      "Raise the project's rate limit or sample in the SDK."
    )
  })
})

describe('the project banner', () => {
  test('speaks only when events are refused or held', () => {
    expect(bannerMessage(null)).toBeNull()
    expect(bannerMessage('disk_low')?.text).toBe(
      'This server is refusing error events: disk is low.'
    )
    expect(bannerMessage('database_unavailable')).toEqual({
      tone: 'error',
      text: 'This server is refusing new error events: the database is unreachable. Events it already accepted are held on disk.',
    })
  })

  test("counts the project's own 429s", () => {
    expect(rateLimitedLine({ rate_limited_requests: 0 })).toBeNull()
    expect(rateLimitedLine({ rate_limited_requests: 1 })).toBe(
      "1 request was refused for this service's rate limit since the server started."
    )
  })
})

test('the bench command points at this server', () => {
  const command = benchCommand('https://temps.example.test')
  expect(command).toContain('--dsn https://PUBLIC_KEY@temps.example.test/')
  expect(command).toContain(
    '--status-url https://temps.example.test/api/error-tracking/ingest-status'
  )
  // The script reads TEMPS_TOKEN itself; a flag would put it in argv.
  expect(command).not.toContain('--api-token')
  expect(command).not.toContain('TEMPS_TOKEN')
})

test('a forwarding row fails while its last error is newer than its last send', () => {
  expect(
    forwardingRowState({
      last_error: 'HTTP 403',
      last_error_at: '2026-12-06T10:00:00Z',
      last_success_at: '2026-12-06T09:00:00Z',
    })
  ).toEqual({ tone: 'error', label: 'Failing' })
  expect(
    forwardingRowState({
      last_error: 'HTTP 403',
      last_error_at: '2026-12-06T09:00:00Z',
      last_success_at: '2026-12-06T10:00:00Z',
    }).label
  ).toBe('Sending')
  expect(forwardingRowState({}).label).toBe('Nothing sent yet')
})
