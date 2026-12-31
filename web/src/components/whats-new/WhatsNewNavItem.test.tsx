// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { act, cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { SidebarProvider } from '@/components/ui/sidebar'
import { markSeenVersion } from '@/lib/whats-new/seen'
import { installBrowserWindow } from '@/test/dom'
import { WhatsNewNavItem } from './WhatsNewNavItem'

installBrowserWindow()
beforeEach(() => localStorage.clear())
afterEach(cleanup)

function mount(latest: string | undefined, path = '/projects') {
  return render(
    <MemoryRouter initialEntries={[path]}>
      <SidebarProvider>
        <ul>
          <WhatsNewNavItem latest={latest} />
        </ul>
      </SidebarProvider>
    </MemoryRouter>
  )
}

test('links to the release notes, unmarked on a browser that has no reading mark yet', () => {
  // A new installation: the release that is running is not news.
  const view = mount('0.3.0')
  const link = view.getByRole('link', { name: "What's new" })
  expect(link.getAttribute('href')).toBe('/whats-new')
  expect(link.querySelector('[data-unread]')).toBeNull()
})

test('marks the notes unread after an upgrade, until they are opened', () => {
  markSeenVersion('0.2.0')
  const view = mount('0.3.0')
  const link = view.getByRole('link', {
    name: "What's new, unread release notes",
  })
  expect(link.querySelector('[data-unread]')).toBeTruthy()

  // The page marks the notes read; the entry follows without a reload.
  act(() => markSeenVersion('0.3.0'))
  expect(view.getByRole('link', { name: "What's new" })).toBe(link)
  expect(link.querySelector('[data-unread]')).toBeNull()
})

test('marks a newer release unread again after an upgrade', () => {
  markSeenVersion('0.3.0')
  const view = mount('0.4.0')
  expect(
    view
      .getByRole('link', { name: "What's new, unread release notes" })
      .querySelector('[data-unread]')
  ).toBeTruthy()
})

test('stays in the menu without a mark when the build has no notes', () => {
  const view = mount('')
  const link = view.getByRole('link', { name: "What's new" })
  expect(link.getAttribute('href')).toBe('/whats-new')
  expect(link.querySelector('[data-unread]')).toBeNull()
})

test('is the entry shown on its own page', () => {
  markSeenVersion('0.3.0')
  const here = mount('0.3.0', '/whats-new')
  expect(
    here.getByRole('link', { name: "What's new" }).getAttribute('data-active')
  ).toBe('true')
  here.unmount()
  expect(
    mount('0.3.0', '/projects')
      .getByRole('link', { name: "What's new" })
      .getAttribute('data-active')
  ).toBe('false')
})
