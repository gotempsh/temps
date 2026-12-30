// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { act, cleanup, render, within } from '@testing-library/react'
import { Toaster } from 'sonner'
import { EVERYTHING, SIMPLE, isAreaOn } from '@/lib/console-areas/areas'
import {
  readConsoleAreas,
  setAreaOn,
  writeConsoleAreas,
} from '@/lib/console-areas/store'
import { installBrowserWindow } from '@/test/dom'
import { offerAreaBack } from './area-actions'
import { AreaOffTag } from './AreaOffTag'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(() => {
  cleanup()
  localStorage.clear()
})

test('a result that opens a page of an area switched off says so', () => {
  writeConsoleAreas(SIMPLE)
  const view = render(
    <>
      <AreaOffTag url="/errors" />
      <AreaOffTag url="/ai-gateway/usage" />
      <AreaOffTag url="/logs" />
      <AreaOffTag url="project:12" />
    </>
  )
  expect(
    [...view.container.querySelectorAll('[data-area-off]')].map((tag) => [
      tag.getAttribute('data-area-off'),
      tag.textContent,
    ])
  ).toEqual([
    ['errors', 'Switched off'],
    ['providers', 'Switched off'],
  ])
})

test('no result is tagged while every area is on, and the tag goes once one is back', () => {
  const view = render(<AreaOffTag url="/errors" />)
  expect(view.container.textContent).toBe('')
  act(() => writeConsoleAreas(SIMPLE))
  expect(view.container.textContent).toBe('Switched off')
  act(() => setAreaOn('errors', true))
  expect(view.container.textContent).toBe('')
})

/** The button of the toast that says `text`: other files' toasts may linger. */
async function toastButton(
  view: ReturnType<typeof render>,
  text: string,
  name: string
) {
  const toast = (await view.findByText(text)).closest('[data-sonner-toast]')
  return within(toast as HTMLElement).getByRole('button', { name })
}

test('opening such a page from search offers to turn the area on, there', async () => {
  writeConsoleAreas(SIMPLE)
  const view = render(<Toaster />)
  act(() => offerAreaBack(readConsoleAreas(), '/monitoring/rules'))
  const turnOn = await toastButton(
    view,
    'Alerts is switched off in your menus',
    'Turn on'
  )
  // Opening the page changed nothing by itself.
  expect(isAreaOn(readConsoleAreas(), 'alerts')).toBe(false)
  act(() => turnOn.click())
  expect(isAreaOn(readConsoleAreas(), 'alerts')).toBe(true)
  expect(isAreaOn(readConsoleAreas(), 'errors')).toBe(false)
  // It says what happened, with the way back.
  const undo = await toastButton(view, 'Alerts is in your menus', 'Undo')
  act(() => undo.click())
  expect(isAreaOn(readConsoleAreas(), 'alerts')).toBe(false)
})

test('nothing is offered for a page whose area is listed', () => {
  writeConsoleAreas(EVERYTHING)
  const view = render(<Toaster />)
  act(() => offerAreaBack(readConsoleAreas(), '/errors'))
  act(() => offerAreaBack(readConsoleAreas(), '/settings/users'))
  expect(view.queryByText('Errors is switched off in your menus')).toBeNull()
})
