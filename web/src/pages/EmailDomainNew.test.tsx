// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SignedIn } from '@/test/signed-in'
import { EmailDomainNew } from './EmailDomainNew'

installBrowserWindow()
afterEach(cleanup)

const RELAY = {
  id: 5,
  name: 'Primary relay',
  provider_type: 'smtp',
  region: '',
  is_active: true,
  credentials: {},
  created_at: '2026-10-12T00:00:00Z',
  updated_at: '2026-10-12T00:00:00Z',
}

function added(status: string) {
  return {
    domain: {
      id: 7,
      domain: 'mail.example.com',
      status,
      needs_review: false,
      provider_id: 5,
      created_at: '2026-10-12T00:00:00Z',
      updated_at: '2026-10-12T00:00:00Z',
    },
    dns_records: [],
  }
}

/** Opens the wizard on the relay and fills in the domain. */
async function configure(role: string, mode: RegExp) {
  const api = mockApi({
    'GET /email-providers': () => jsonResponse([RELAY]),
    'GET /email-providers/5/discoverable-domains': () =>
      jsonResponse({ supported: false, domains: [] }),
    'POST /email-domains': () => jsonResponse(added('pending')),
    'POST /email-domains/7/verify': () => jsonResponse(added('verified')),
    'POST /email-domains/import': () => jsonResponse(added('verified')),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <SignedIn role={role}>
        <MemoryRouter initialEntries={['/email/domains/new?provider=5']}>
          <BreadcrumbProvider>
            <Routes>
              <Route path="/email/domains/new" element={<EmailDomainNew />} />
              <Route path="/email/domains/:id" element={<p>domain page</p>} />
            </Routes>
          </BreadcrumbProvider>
        </MemoryRouter>
      </SignedIn>
    </QueryClientProvider>
  )
  fireEvent.click(await view.findByText(mode))
  fireEvent.click(view.getByRole('button', { name: /next|continue/i }))
  fireEvent.change(await view.findByLabelText(/^domain/i), {
    target: { value: 'mail.example.com' },
  })
  fireEvent.click(view.getByRole('button', { name: /next|continue/i }))
  return { api, view }
}

for (const [role, enables] of [
  ['admin', true],
  ['user', false],
] as const) {
  test(`${role}: a new SMTP domain is ${enables ? 'enabled right away' : 'added and left for an administrator to enable'}`, async () => {
    const { api, view } = await configure(role, /Create new domain/)
    fireEvent.click(await view.findByRole('button', { name: 'Add domain' }))
    await view.findByText('domain page')
    expect(api.called('POST', '/email-domains')).toBe(true)
    expect(api.called('POST', '/email-domains/7/verify')).toBe(enables)
    api.restore()
  })

  test(`${role}: importing an SMTP domain is ${enables ? 'possible' : 'refused before anything is sent'}`, async () => {
    const { api, view } = await configure(role, /Import existing domain/)
    if (enables) {
      fireEvent.click(
        await view.findByRole('button', { name: 'Import domain' })
      )
      await view.findByText('domain page')
    } else {
      await view.findByText(/Only an instance administrator can import/)
      expect(view.queryByRole('button', { name: 'Import domain' })).toBeNull()
    }
    await waitFor(() =>
      expect(api.called('POST', '/email-domains/import')).toBe(enables)
    )
    api.restore()
  })
}
