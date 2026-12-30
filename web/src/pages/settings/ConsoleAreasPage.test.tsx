// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import {
  EVERYTHING,
  OPTIONAL_AREAS,
  OPTIONAL_AREA_GROUPS,
  SIMPLE,
  isAreaOn,
} from '@/lib/console-areas/areas'
import {
  readConsoleAreas,
  readStoredConsoleAreas,
  writeConsoleAreas,
} from '@/lib/console-areas/store'
import { installBrowserWindow } from '@/test/dom'
import { mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { ConsoleAreasPage } from './ConsoleAreasPage'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(() => {
  cleanup()
  restoreAllMockApis()
  localStorage.clear()
})

function renderPage() {
  mockApi({})
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/settings/console']}>
        <BreadcrumbProvider>
          <ConsoleAreasPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const switches = (container: HTMLElement) =>
  [...container.querySelectorAll('[role="switch"][data-area]')] as HTMLElement[]
const checked = (radio: HTMLElement) => radio.getAttribute('aria-checked')

test('every optional area has a switch, named and described; the core has none', () => {
  const view = renderPage()
  expect(
    switches(view.container).map((item) => item.getAttribute('data-area'))
  ).toEqual(OPTIONAL_AREAS.map((area) => area.id))
  // Each switch is named by its area.
  expect(view.getByRole('switch', { name: 'Errors' })).toBeTruthy()
  expect(
    view.getByText('Review application issues across services.')
  ).toBeTruthy()
  // The core has no switch; "Start simple" is where it is named.
  expect(view.queryByRole('switch', { name: 'Logs' })).toBeNull()
  expect(
    view.getByRole('radio', { name: /Start simple/ }).textContent
  ).toContain('Projects, Logs, Server, Databases, Domains, Git, Assistant.')
})

test('a browser that never chose shows everything on, and stores nothing by being opened', () => {
  const view = renderPage()
  for (const item of switches(view.container))
    expect(checked(item)).toBe('true')
  expect(checked(view.getByRole('radio', { name: /Show everything/ }))).toBe(
    'true'
  )
  expect(readStoredConsoleAreas()).toBeNull()
})

test('"Start simple" switches every optional area off at once', () => {
  const view = renderPage()
  fireEvent.click(view.getByRole('radio', { name: /Start simple/ }))
  expect(readConsoleAreas()).toEqual(SIMPLE)
  for (const item of switches(view.container))
    expect(checked(item)).toBe('false')
  expect(checked(view.getByRole('radio', { name: /Start simple/ }))).toBe(
    'true'
  )
})

test('one switch changes one area, and neither starting point is then selected', () => {
  writeConsoleAreas(SIMPLE)
  const view = renderPage()
  fireEvent.click(view.getByRole('switch', { name: 'Email' }))
  expect(isAreaOn(readConsoleAreas(), 'email')).toBe(true)
  expect(isAreaOn(readConsoleAreas(), 'errors')).toBe(false)
  expect(checked(view.getByRole('switch', { name: 'Email' }))).toBe('true')
  expect(checked(view.getByRole('radio', { name: /Start simple/ }))).toBe(
    'false'
  )
  expect(checked(view.getByRole('radio', { name: /Show everything/ }))).toBe(
    'false'
  )
  // Back off: the short console again.
  fireEvent.click(view.getByRole('switch', { name: 'Email' }))
  expect(checked(view.getByRole('radio', { name: /Start simple/ }))).toBe(
    'true'
  )
})

test('"Show everything" brings every area back', () => {
  writeConsoleAreas(SIMPLE)
  const view = renderPage()
  fireEvent.click(view.getByRole('radio', { name: /Show everything/ }))
  expect(readConsoleAreas()).toEqual(EVERYTHING)
})

test('the page says where the choice applies, in one line', () => {
  const view = renderPage()
  expect(view.getByText('Applies to this browser.')).toBeTruthy()
})

test('each group of switches is a region named by its heading', () => {
  const view = renderPage()
  // A label with a space in it is still one name.
  for (const group of OPTIONAL_AREA_GROUPS)
    expect(view.getByRole('region', { name: group.label })).toBeTruthy()
  expect(OPTIONAL_AREA_GROUPS.map((group) => group.label)).toContain(
    'Across projects'
  )
})
