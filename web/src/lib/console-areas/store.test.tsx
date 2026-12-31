// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { refuseStorage } from '@/test/refuse-storage'
import { EVERYTHING, SIMPLE, isAreaOn } from './areas'
import {
  CONSOLE_AREAS_KEY,
  readConsoleAreas,
  readStoredConsoleAreas,
  setAreaOn,
  useConsoleAreas,
  useHasChosenConsoleAreas,
  writeConsoleAreas,
} from './store'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(() => {
  cleanup()
  localStorage.clear()
})

test('a browser that never chose lists every area, as the console always did', () => {
  expect(readStoredConsoleAreas()).toBeNull()
  expect(readConsoleAreas()).toBe(EVERYTHING)
})

test('a choice is kept in the browser and read back', () => {
  writeConsoleAreas(SIMPLE)
  expect(JSON.parse(localStorage.getItem(CONSOLE_AREAS_KEY) ?? '')).toEqual({
    base: 'simple',
    except: [],
  })
  expect(readConsoleAreas()).toEqual(SIMPLE)
  // The same object while nothing changed, as the subscription requires.
  expect(readConsoleAreas()).toBe(readConsoleAreas())
})

test('a damaged value reads as never chosen', () => {
  localStorage.setItem(CONSOLE_AREAS_KEY, '{not json')
  expect(readStoredConsoleAreas()).toBeNull()
  localStorage.setItem(CONSOLE_AREAS_KEY, '{"base":"compact","except":[]}')
  expect(readStoredConsoleAreas()).toBeNull()
  expect(readConsoleAreas()).toBe(EVERYTHING)
})

test('switching one area keeps the rest of the choice', () => {
  writeConsoleAreas(SIMPLE)
  setAreaOn('errors', true)
  expect(isAreaOn(readConsoleAreas(), 'errors')).toBe(true)
  expect(isAreaOn(readConsoleAreas(), 'traces')).toBe(false)
  setAreaOn('errors', false)
  expect(readConsoleAreas()).toEqual(SIMPLE)
})

test('switching an area off from a browser that never chose starts from everything', () => {
  setAreaOn('email', false)
  expect(readStoredConsoleAreas()).toEqual({
    base: 'everything',
    except: ['email'],
  })
})

function Probe() {
  const areas = useConsoleAreas()
  const chosen = useHasChosenConsoleAreas()
  return (
    <p>
      {chosen ? 'chosen' : 'never chosen'}: errors{' '}
      {isAreaOn(areas, 'errors') ? 'on' : 'off'}
    </p>
  )
}

test('what is on screen follows the choice as it changes', () => {
  const view = render(<Probe />)
  expect(view.getByText('never chosen: errors on')).toBeTruthy()
  act(() => writeConsoleAreas(SIMPLE))
  expect(view.getByText('chosen: errors off')).toBeTruthy()
  act(() => setAreaOn('errors', true))
  expect(view.getByText('chosen: errors on')).toBeTruthy()
})

test('a choice made in another tab applies to this one', () => {
  const view = render(<Probe />)
  act(() => {
    localStorage.setItem(
      CONSOLE_AREAS_KEY,
      JSON.stringify({ base: 'simple', except: [] })
    )
    window.dispatchEvent(
      new StorageEvent('storage', { key: CONSOLE_AREAS_KEY })
    )
  })
  expect(view.getByText('chosen: errors off')).toBeTruthy()
})

test('a choice storage refuses still applies for the rest of the visit', () => {
  const view = render(<Probe />)
  const restore = refuseStorage()
  try {
    act(() => writeConsoleAreas(SIMPLE))
    expect(view.getByText('chosen: errors off')).toBeTruthy()
    act(() => setAreaOn('errors', true))
    expect(view.getByText('chosen: errors on')).toBeTruthy()
    expect(isAreaOn(readConsoleAreas(), 'traces')).toBe(false)
    // Nothing reached storage.
    expect(localStorage.getItem(CONSOLE_AREAS_KEY)).toBeNull()
  } finally {
    restore()
  }
  // Once storage takes a write again, it is the stored choice that counts.
  act(() => writeConsoleAreas(EVERYTHING))
  expect(JSON.parse(localStorage.getItem(CONSOLE_AREAS_KEY) ?? '')).toEqual({
    base: 'everything',
    except: [],
  })
  expect(readConsoleAreas()).toEqual(EVERYTHING)
})
