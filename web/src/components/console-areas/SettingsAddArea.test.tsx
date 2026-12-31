// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, useLocation } from 'react-router'
import { Sheet, SheetContent, SheetTitle } from '@/components/ui/sheet'
import { SidebarProvider } from '@/components/ui/sidebar'
import { SIMPLE, isAreaOn, withArea } from '@/lib/console-areas/areas'
import { readConsoleAreas, writeConsoleAreas } from '@/lib/console-areas/store'
import { installBrowserWindow } from '@/test/dom'
import { SettingsAddArea } from './SettingsAddArea'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(() => {
  cleanup()
  localStorage.clear()
})

function Where() {
  return <p data-testid="where">{useLocation().pathname}</p>
}

function mount(path = '/settings/users') {
  return render(
    <MemoryRouter initialEntries={[path]}>
      <SidebarProvider>
        <SettingsAddArea />
        <Where />
      </SidebarProvider>
    </MemoryRouter>
  )
}

async function openMenu(view: ReturnType<typeof mount>) {
  fireEvent.pointerDown(view.getByRole('button', { name: 'Add an area' }), {
    button: 0,
    ctrlKey: false,
  })
  return view.findByRole('menu')
}

const listed = (menu: HTMLElement) =>
  [...menu.querySelectorAll('[data-area-off]')].map((item) =>
    item.getAttribute('data-area-off')
  )

test('the Settings menu offers the areas of its own that are switched off', async () => {
  writeConsoleAreas(SIMPLE)
  const view = mount()
  const menu = await openMenu(view)
  // Only what Settings lists: Errors and the other views are the Projects page's.
  expect(listed(menu)).toEqual([
    'email',
    'status-pages',
    'workflows',
    'proxy',
    'providers',
    'connect',
    'sandboxes',
    'vault',
  ])
  expect(menu.textContent).toContain(
    'Send transactional email from your services.'
  )
})

test('choosing one lists it again and opens it', async () => {
  writeConsoleAreas(SIMPLE)
  const view = mount()
  const menu = await openMenu(view)
  fireEvent.click(menu.querySelector('[data-area-off="email"]') as Element)
  await waitFor(() =>
    expect(view.getByTestId('where').textContent).toBe('/email')
  )
  expect(isAreaOn(readConsoleAreas(), 'email')).toBe(true)
  expect(isAreaOn(readConsoleAreas(), 'vault')).toBe(false)
})

test('the list opens above the drawer that holds the menu on a phone', async () => {
  writeConsoleAreas(SIMPLE)
  const menu = await openMenu(mount())
  const layer = (name: string) =>
    Number(/(?:^|\s)z-\[?(\d+)\]?(?:\s|$)/.exec(name)?.[1])
  // The drawer and its backdrop are the sheet's own layer.
  const { container } = render(
    <Sheet open>
      <SheetContent aria-describedby={undefined}>
        <SheetTitle>Menu</SheetTitle>
      </SheetContent>
    </Sheet>
  )
  const drawer = container.ownerDocument.querySelector(
    '[role="dialog"]'
  ) as HTMLElement
  expect(layer(drawer.className)).toBeGreaterThan(0)
  expect(layer(menu.className)).toBeGreaterThan(layer(drawer.className))
})

test('there is no row while every area of Settings is listed', () => {
  // Errors is off, but it is not an entry of Settings.
  writeConsoleAreas({ base: 'everything', except: ['errors'] })
  const view = mount()
  expect(view.queryByRole('button', { name: 'Add an area' })).toBeNull()
})

test('the area whose page is shown is an entry already, so it is not offered', async () => {
  writeConsoleAreas(
    withArea(withArea(SIMPLE, 'workflows', true), 'vault', true)
  )
  const view = mount('/proxy-logs')
  const menu = await openMenu(view)
  expect(listed(menu)).not.toContain('proxy')
  expect(listed(menu)).toContain('email')
  expect(listed(menu)).not.toContain('vault')
})
