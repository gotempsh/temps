// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import type { SentryEvent } from '@/types/sentry'
import { SentryEventDetail } from './SentryEventDetail'

installBrowserWindow()
afterEach(cleanup)

test('the icon-only copy buttons say what they copy', () => {
  const event = {
    sentry: {
      event_id: '0123456789abcdef0123456789abcdef',
      level: 'error',
      timestamp: '2026-12-01T10:00:00Z',
      exception: {
        values: [
          {
            type: 'PaymentFailed',
            value: 'Card declined',
            stacktrace: {
              frames: [
                { function: 'checkout', filename: 'Cart.kt', lineno: 4 },
              ],
            },
          },
        ],
      },
    },
  } as unknown as SentryEvent
  const view = render(
    <MemoryRouter>
      <SentryEventDetail event={event} showRawData={false} />
    </MemoryRouter>
  )
  expect(view.getByRole('button', { name: 'Copy exception' })).toBeTruthy()
  expect(view.getByRole('button', { name: 'Copy stack trace' })).toBeTruthy()
})
