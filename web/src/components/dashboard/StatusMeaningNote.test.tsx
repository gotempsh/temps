// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { STATUS_MEANING_NOTE_KEY, StatusMeaningNote } from './StatusMeaningNote'

installBrowserWindow()
afterEach(() => {
  cleanup()
  window.localStorage.clear()
})

test('says once what Down means now, and where a route problem shows', () => {
  const view = render(<StatusMeaningNote show />)
  const note = view.getByRole('status')
  expect(note.textContent).toContain('Down now means the app does not answer')
  expect(note.textContent).toContain('not reachable')
  expect(note.textContent).toContain('alarm')
})

test('dismissed, it does not come back', () => {
  const view = render(<StatusMeaningNote show />)
  fireEvent.click(view.getByRole('button', { name: 'Dismiss' }))
  expect(view.queryByRole('status')).toBeNull()
  expect(window.localStorage.getItem(STATUS_MEANING_NOTE_KEY)).toBe('1')
  cleanup()
  // The next visit, and every one after.
  expect(render(<StatusMeaningNote show />).queryByRole('status')).toBeNull()
})

test('an install with no service yet has nothing to be told', () => {
  const view = render(<StatusMeaningNote show={false} />)
  expect(view.queryByRole('status')).toBeNull()
  // Not counted as seen: it is said once there is something it is about.
  expect(window.localStorage.getItem(STATUS_MEANING_NOTE_KEY)).toBeNull()
  view.rerender(<StatusMeaningNote show />)
  expect(view.getByRole('status')).toBeTruthy()
})

test('without storage it can still be dismissed for the visit', () => {
  const storage = window.localStorage
  const setItem = storage.setItem
  storage.setItem = () => {
    throw new Error('storage is disabled')
  }
  try {
    const view = render(<StatusMeaningNote show />)
    fireEvent.click(view.getByRole('button', { name: 'Dismiss' }))
    expect(view.queryByRole('status')).toBeNull()
  } finally {
    storage.setItem = setItem
  }
})
