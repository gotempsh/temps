// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { staleDatabaseLine, type ScanSummary } from '@/lib/scan-verdict'
import { StaleDatabaseNotice } from './StaleDatabaseNotice'

const REASON = 'failed to download vulnerability DB: timeout'

function scan(overrides: Partial<ScanSummary> = {}): ScanSummary {
  return {
    status: 'completed',
    critical_count: 0,
    high_count: 0,
    medium_count: 0,
    low_count: 0,
    unknown_count: 0,
    database_updated_at: '2026-12-20T08:00:00Z',
    database_refresh_error: REASON,
    stale_database: 'vulnerability',
    ...overrides,
  }
}

describe('StaleDatabaseNotice', () => {
  test('says which database was used and keeps the reason in a tooltip', () => {
    const stale = scan()
    const html = renderToStaticMarkup(<StaleDatabaseNotice scan={stale} />)
    expect(html).toContain(staleDatabaseLine(stale))
    expect(html).toContain('No vulnerabilities found with an outdated database')
    expect(html).toContain(`title="${REASON}"`)
    expect(html).not.toContain('font-mono')
  })

  test('shows the reason in the text where there is room for it', () => {
    const html = renderToStaticMarkup(
      <StaleDatabaseNotice scan={scan({ high_count: 3 })} showReason />
    )
    expect(html).toContain('Outdated vulnerability database')
    expect(html).toContain(`>${REASON}</p>`)
    expect(html).not.toContain('title=')
  })

  test('a scan with only findings of unknown severity did not find nothing', () => {
    const html = renderToStaticMarkup(
      <StaleDatabaseNotice scan={scan({ unknown_count: 1 })} />
    )
    expect(html).not.toContain('No vulnerabilities found')
    expect(html).toContain('Outdated vulnerability database')
  })

  test('names the Java index when that is the old one', () => {
    const stale = scan({
      high_count: 1,
      stale_database: 'java',
      java_database_updated_at: '2026-10-02T00:21:07Z',
    })
    const html = renderToStaticMarkup(<StaleDatabaseNotice scan={stale} />)
    expect(html).toContain('Outdated Java index')
    expect(html).toContain(staleDatabaseLine(stale))
    expect(html).toContain('the Java index published')
    expect(html).not.toContain('advisories')
  })

  test('renders nothing for a scan whose database was refreshed', () => {
    for (const refreshed of [
      scan({ database_refresh_error: null }),
      scan({ database_refresh_error: undefined, database_updated_at: null }),
      scan({ status: 'failed' }),
    ]) {
      expect(
        renderToStaticMarkup(<StaleDatabaseNotice scan={refreshed} />)
      ).toBe('')
    }
  })
})
