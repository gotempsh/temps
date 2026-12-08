// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import type { ProjectIngestStatus } from '@/api/client'
import { IngestHealthNotice } from './IngestHealthBanner'

const NOW = Date.parse('2026-12-07T12:00:00Z')

const status = (
  overrides: Partial<ProjectIngestStatus> = {}
): ProjectIngestStatus => ({
  accepting: true,
  counted_since: '2026-12-07T08:00:00Z',
  rate_limited_requests: 0,
  last_rate_limited_at: null,
  reason: null,
  ...overrides,
})

const html = (value: ProjectIngestStatus, admin = false) =>
  renderToStaticMarkup(
    <MemoryRouter>
      <IngestHealthNotice status={value} admin={admin} now={NOW} />
    </MemoryRouter>
  )

describe('IngestHealthNotice', () => {
  test('says nothing while ingest is healthy', () => {
    expect(html(status())).toBe('')
  })

  test('says when events are refused, linking admins to the server status', () => {
    const out = html(status({ accepting: false, reason: 'disk_low' }), true)
    expect(out).toContain('This server is refusing error events: disk is low.')
    expect(out).toContain('href="/settings/error-ingest"')
    expect(out).toContain('Server status')
  })

  test('a member sees the state without the admin link', () => {
    const out = html(
      status({ accepting: false, reason: 'database_unavailable' })
    )
    expect(out).toContain('refusing new error events')
    expect(out).not.toContain('Nothing is lost')
    expect(out).not.toContain('Server status')
  })

  test("only a recent 429 for the project's limit interrupts", () => {
    expect(
      html(
        status({
          rate_limited_requests: 5,
          last_rate_limited_at: '2026-12-07T11:30:00Z',
        })
      )
    ).toContain('5 requests were refused for this service')
    expect(
      html(
        status({
          rate_limited_requests: 5,
          last_rate_limited_at: '2026-12-07T09:00:00Z',
        })
      )
    ).toBe('')
  })
})
