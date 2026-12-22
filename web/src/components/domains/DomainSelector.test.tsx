// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { DomainSelector } from './DomainSelector'

installBrowserWindow()
afterEach(cleanup)

const domain = {
  id: 1,
  domain: '*.apps.example.test',
  status: 'active',
  verification_method: 'dns-01',
  is_wildcard: true,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

const duplicate = {
  ...domain,
  id: 2,
  domain: '*.old.example.test',
  duplicate_of: '*.old.example.test',
  superseded_at: '2026-12-01T00:00:00Z',
}

/** Opens the selector on one page of `total` domains, a duplicate among them. */
async function openSelector(total: number) {
  const api = mockApi({
    'GET /domains': () => jsonResponse({ domains: [domain, duplicate], total }),
    'GET /settings': () => jsonResponse({}),
    'GET /ingress/connectors': () => jsonResponse({ connectors: [], total: 0 }),
    'GET /ingress/hostnames': () => jsonResponse([]),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <DomainSelector value="" onValueChange={() => {}} />
    </QueryClientProvider>
  )
  fireEvent.click(view.getByRole('combobox'))
  await view.findByText('*.apps.example.test')
  return {
    view,
    close: () => {
      view.unmount()
      client.clear()
      api.restore()
    },
  }
}

/** A duplicate keeps the status it had, though its certificate is not served. */
test('a duplicate is not offered as a domain to pick', async () => {
  const { view, close } = await openSelector(2)
  try {
    expect(view.queryByText('*.old.example.test')).toBeNull()
    // Nothing else can be found by searching for it either.
    expect(view.queryByText(/type to search/)).toBeNull()
  } finally {
    close()
  }
})

test('a longer list says that searching finds more', async () => {
  const { view, close } = await openSelector(60)
  try {
    expect(view.getByText(/Showing the first 1 .*search for more/)).toBeTruthy()
  } finally {
    close()
  }
})
