// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import type { AlarmNotificationResponse } from '@/api/client'
import { AlarmNotificationNote } from './AlarmNotificationNote'

installBrowserWindow()
afterEach(cleanup)

const failed: AlarmNotificationResponse = {
  kind: 'fired',
  status: 'failed',
  attempts: 10,
  reason: 'slack: HTTP 500',
}

function note(notification: AlarmNotificationResponse | null | undefined) {
  cleanup()
  return render(
    <MemoryRouter>
      <AlarmNotificationNote notification={notification} />
    </MemoryRouter>
  ).container
}

test('a notification nobody got says so, why, and where to fix it', () => {
  const view = note(failed)
  expect(view.textContent).toContain('Notification not delivered')
  expect(view.querySelector('[title]')?.getAttribute('title')).toBe(
    'slack: HTTP 500'
  )
  expect(view.querySelector('a')?.getAttribute('href')).toBe(
    '/settings/notifications'
  )

  expect(note({ ...failed, kind: 'resolved' }).textContent).toContain(
    'Recovery not delivered'
  )

  const unrouted = note({ ...failed, status: 'no_destination' })
  expect(unrouted.textContent).toContain('No destination to notify')
  expect(unrouted.querySelector('a')).not.toBeNull()
})

test('a failed attempt says when the next one is', () => {
  const pending = {
    ...failed,
    status: 'pending',
    attempts: 2,
    next_attempt_at: new Date(Date.now() + 10 * 60_000).toISOString(),
  }
  const view = note(pending)
  expect(view.textContent).toBe('Retrying in 10 minutes')
  expect(view.querySelector('[title]')?.getAttribute('title')).toContain(
    'slack: HTTP 500. Attempts: 2. Next: '
  )
  expect(
    note({ ...pending, next_attempt_at: new Date(0).toISOString() }).textContent
  ).toBe('Retrying now')
})

test('a repeat that was held back says so', () => {
  expect(note({ ...failed, status: 'throttled' }).textContent).toBe(
    'Not repeated'
  )
})

test('a delivered notification, or none, adds nothing', () => {
  expect(note({ ...failed, status: 'delivered' }).textContent).toBe('')
  expect(note(null).textContent).toBe('')
  expect(note(undefined).textContent).toBe('')
})
