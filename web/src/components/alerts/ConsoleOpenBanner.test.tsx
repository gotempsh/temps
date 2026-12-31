// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { getAdminGateOptions } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { ConsoleOpenBanner } from './ConsoleOpenBanner'

afterEach(() => {
  cleanup()
  localStorage.clear()
})

function banner({ open = true, role = 'admin', path = '/projects' } = {}) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getAdminGateOptions().queryKey, {
    allowed_ips: open ? [] : ['10.0.0.0/8'],
    allowed_hosts: [],
    trust_forwarded_for: false,
    source: 'db',
    editable: true,
    open,
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role } } as never}>
        <MemoryRouter initialEntries={[path]}>
          <ConsoleOpenBanner />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('tells an administrator the console is open and links to the fix', () => {
  const view = banner()
  expect(view.getByRole('status').textContent).toContain(
    'The console is open to everyone'
  )
  expect(
    view.getByRole('link', { name: 'Limit access' }).getAttribute('href')
  ).toBe('/settings/security')
})

test('is gone once a list limits the console, and on the page that sets it', () => {
  expect(banner({ open: false }).container.textContent).toBe('')
  cleanup()
  expect(banner({ path: '/settings/security' }).container.textContent).toBe('')
})

test('stays dismissed', () => {
  const view = banner()
  fireEvent.click(
    view.getByRole('button', { name: 'Dismiss open console notice' })
  )
  expect(view.container.textContent).toBe('')
  cleanup()
  expect(banner().container.textContent).toBe('')
})

test('an answer cached for an administrator is not shown to anybody else', () => {
  expect(banner({ role: 'user' }).container.textContent).toBe('')
})
