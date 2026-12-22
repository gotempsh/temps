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

/** A duplicate keeps the status it had, though its certificate is not served. */
test('a duplicate is not offered as a domain to pick', async () => {
  const api = mockApi({
    'GET /domains': () =>
      jsonResponse({
        domains: [
          domain,
          {
            ...domain,
            id: 2,
            domain: '*.old.example.test',
            duplicate_of: '*.old.example.test',
            superseded_at: '2026-12-01T00:00:00Z',
          },
        ],
        total: 2,
      }),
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
  try {
    fireEvent.click(view.getByRole('combobox'))
    await view.findByText('*.apps.example.test')
    expect(view.queryByText('*.old.example.test')).toBeNull()
  } finally {
    view.unmount()
    client.clear()
    api.restore()
  }
})
