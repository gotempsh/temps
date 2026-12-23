// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ProjectResponse, ScanResponse } from '@/api/client'
import { ScanSeverityBadge, SecurityScansHeader } from './SecurityOverview'

function render(enabled: boolean) {
  const project = {
    id: 7,
    slug: 'shop',
    vulnerability_scanning_enabled: enabled,
  } as ProjectResponse
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <SecurityScansHeader project={project} />
    </QueryClientProvider>
  )
}

describe('SecurityScansHeader', () => {
  test('offers an on/off switch on the scans page itself', () => {
    const html = render(false)
    expect(html).toContain('role="switch"')
    expect(html).toContain('id="vulnerability-scanning"')
    expect(html).toContain('for="vulnerability-scanning"')
    expect(html).toContain('aria-checked="false"')
    expect(html).not.toContain('/settings/security')
  })

  test('reflects the project setting when scanning is on', () => {
    expect(render(true)).toContain('aria-checked="true"')
  })
})

describe('ScanSeverityBadge', () => {
  function badge(overrides: Partial<ScanResponse> = {}) {
    const scan: ScanResponse = {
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
      created_at: '2026-12-21T10:00:00Z',
      updated_at: '2026-12-21T10:02:00Z',
      ...overrides,
    }
    return renderToStaticMarkup(<ScanSeverityBadge scan={scan} />)
  }

  test('a scan with no findings is clean', () => {
    const html = badge()
    expect(html).toContain('Clean')
    expect(html).toContain('text-green-700')
  })

  test('a scan with no findings and a database that could not be refreshed is not', () => {
    const reason = 'failed to download vulnerability DB: timeout'
    const html = badge({ database_refresh_error: reason })
    expect(html).not.toContain('Clean')
    expect(html).not.toContain('text-green-700')
    expect(html).toContain('text-amber-700')
    expect(html).toContain(`title="Outdated database: ${reason}"`)
    // Beside a tab's name there is room for one word; the rest is for
    // screen readers and the tooltip.
    expect(html).toContain('Outdated<span class="sr-only"> database</span>')
  })

  test('a scan with only findings of unknown severity is not clean', () => {
    for (const database_refresh_error of [undefined, 'timeout']) {
      const html = badge({
        total_count: 1,
        unknown_count: 1,
        database_refresh_error,
      })
      expect(html).toContain('1 Vulnerabilities')
      expect(html).not.toContain('Clean')
      expect(html).not.toContain('Outdated')
    }
  })

  test('findings outrank the state of the database', () => {
    const html = badge({
      critical_count: 1,
      database_refresh_error: 'timeout',
    })
    expect(html).toContain('1 Critical')
  })
})
