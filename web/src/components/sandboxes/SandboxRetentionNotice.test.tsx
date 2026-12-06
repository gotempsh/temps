// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import {
  SandboxRetentionNotice,
  STOPPED_SANDBOX_RETENTION_HREF,
} from './SandboxRetentionNotice'

const NOW = Date.parse('2026-06-10T12:00:00Z')

function render(destroysAt: string | null | undefined) {
  return renderToStaticMarkup(
    <MemoryRouter>
      <SandboxRetentionNotice destroysAt={destroysAt} now={NOW} />
    </MemoryRouter>
  )
}

describe('SandboxRetentionNotice', () => {
  test('renders nothing when retention will not destroy the sandbox', () => {
    expect(render(null)).toBe('')
    expect(render(undefined)).toBe('')
  })

  test('says when a stopped sandbox is deleted and links to the setting', () => {
    const html = render('2026-06-15T12:00:00Z')
    expect(html).toContain('Deleted ')
    expect(html).toContain('unless resumed')
    expect(html).not.toContain('next retention pass')
    expect(html).toContain(`href="${STOPPED_SANDBOX_RETENTION_HREF}"`)
    expect(html).toContain('Retention period')
  })

  test('a date already passed reads as the next retention pass', () => {
    const html = render('2026-06-01T12:00:00Z')
    expect(html).toContain('Deleted on the next retention pass unless resumed')
  })
})
