// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, spyOn, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { toast } from 'sonner'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { ResolveMenu } from './ResolveMenu'

installBrowserWindow()

const originalClipboard = Object.getOwnPropertyDescriptor(
  globalThis.navigator,
  'clipboard'
)
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
  if (originalClipboard)
    Object.defineProperty(globalThis.navigator, 'clipboard', originalClipboard)
  else Reflect.deleteProperty(globalThis.navigator, 'clipboard')
})

test('resolving with a commit copies the Fixes line, says so, and keeps the menu open', async () => {
  const copied = spyOn(toast, 'success').mockImplementation(() => 'id')
  const writeText = mock(async (_value: string) => undefined)
  Object.defineProperty(globalThis.navigator, 'clipboard', {
    configurable: true,
    value: { writeText },
  })
  const onResolve = mock(() => undefined)
  const view = render(<ResolveMenu onResolve={onResolve} shortId="SHOP-12" />)
  fireEvent.pointerDown(
    view.getByRole('button', { name: 'More ways to close the group' }),
    { button: 0, ctrlKey: false }
  )
  const item = await view.findByRole('menuitem', {
    name: "Copy 'Fixes SHOP-12'",
  })
  fireEvent.click(item)

  await waitFor(() => expect(writeText).toHaveBeenCalledWith('Fixes SHOP-12'))
  await waitFor(() =>
    expect(item.querySelector('svg')?.getAttribute('class')).toContain(
      'lucide-check'
    )
  )
  // The check mark sits at the edge of a menu item: a toast confirms it.
  expect(copied).toHaveBeenCalledWith("Copied 'Fixes SHOP-12'", {
    description:
      'Put it in the commit message. The issue resolves when the commit is pushed.',
  })
  expect(view.getByRole('menu')).toBeTruthy()
  expect(onResolve).not.toHaveBeenCalled()
})

test('without a short ID there is nothing to copy', async () => {
  const view = render(<ResolveMenu onResolve={() => undefined} />)
  fireEvent.pointerDown(
    view.getByRole('button', { name: 'More ways to close the group' }),
    { button: 0, ctrlKey: false }
  )
  await view.findByText('Resolve now')
  expect(view.queryByText('Resolve with a commit')).toBeNull()
})

test('without a connected repository it links the setup instead of promising a resolve on push', async () => {
  const view = render(
    <MemoryRouter>
      <ResolveMenu
        onResolve={() => undefined}
        shortId="SHOP-12"
        repositorySetupHref="/projects/shop/settings/git"
      />
    </MemoryRouter>
  )
  fireEvent.pointerDown(
    view.getByRole('button', { name: 'More ways to close the group' }),
    { button: 0, ctrlKey: false }
  )
  const item = await view.findByRole('menuitem', {
    name: /Connect a repository/,
  })
  expect(item.getAttribute('href')).toBe('/projects/shop/settings/git')
  expect(item.textContent).toContain('cannot resolve the issue')
  expect(view.queryByRole('menuitem', { name: /Copy 'Fixes/ })).toBeNull()
})
