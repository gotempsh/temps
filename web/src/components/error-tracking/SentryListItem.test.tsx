// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import type { SentryEvent } from '@/types/sentry'
import { SentryListItem } from './SentryListItem'

const event = {
  sentry: {
    event_id: 'a'.repeat(32),
    timestamp: '2026-12-06T10:00:00Z',
    level: 'error',
  },
} as unknown as SentryEvent

test('an event with files shows a paperclip and their count', () => {
  const html = renderToStaticMarkup(
    <SentryListItem event={event} attachmentCount={2} />
  )
  expect(html).toContain('2 files attached')
  expect(renderToStaticMarkup(<SentryListItem event={event} />)).not.toContain(
    'attached'
  )
})
