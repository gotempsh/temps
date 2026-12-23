// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installBrowserWindow } from '@/test/dom'
import DnsProviderDetail from './DnsProviderDetail'

installBrowserWindow()
afterEach(() => {
  cleanup()
  // Sonner keeps its toasts in a module-level store shared by every test.
  toast.dismiss()
})

const PROVIDER = {
  id: 4,
  name: 'Example DNS',
  provider_type: 'desec',
  description: null,
  is_active: true,
  flat_hostnames_supported: false,
  credentials: {},
  last_error: null,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

function zone(overrides: Record<string, unknown>) {
  return {
    id: 9,
    provider_id: 4,
    domain: 'example.com',
    zone_id: 'example.com',
    auto_manage: true,
    proxied_by_default: false,
    verified: true,
    verified_at: '2026-01-01T00:00:00Z',
    verification_error: null,
    generated_hostname_mode: 'standard',
    sync_generated_records: false,
    zone_access_ok: null,
    zone_access_error: null,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}

function renderPage() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/dns-providers/4']}>
        <BreadcrumbProvider>
          <Routes>
            <Route path="/dns-providers/:id" element={<DnsProviderDetail />} />
          </Routes>
        </BreadcrumbProvider>
        <Toaster />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const UNCONFIRMED = /Write access is not confirmed until the first DNS change/

test('a verified zone whose write access the provider cannot confirm says so', async () => {
  const api = mockApi({
    'GET /dns-providers/4': () => jsonResponse(PROVIDER),
    'GET /dns-providers/4/domains': () =>
      jsonResponse([zone({ verified: true, zone_access_ok: null })]),
    'GET /dns-providers/4/zones': () => jsonResponse({ zones: [] }),
  })
  const view = renderPage()

  expect(await view.findByText('Write access not confirmed')).toBeTruthy()
  const explanation = view.getByText(UNCONFIRMED)
  expect(explanation.textContent).toContain('Temps found this zone')
  expect(explanation.textContent).toContain('token’s policy must allow')
  expect(view.queryByText('Token lacks zone access')).toBeNull()
  api.restore()
})

test('a zone that was never verified, or whose access was confirmed, shows no unconfirmed write access', async () => {
  const api = mockApi({
    'GET /dns-providers/4': () => jsonResponse(PROVIDER),
    'GET /dns-providers/4/domains': () =>
      jsonResponse([
        zone({
          id: 9,
          domain: 'never-verified.example',
          verified: false,
          verified_at: null,
          zone_access_ok: null,
        }),
        zone({
          id: 10,
          domain: 'confirmed.example',
          verified: true,
          zone_access_ok: true,
        }),
      ]),
    'GET /dns-providers/4/zones': () => jsonResponse({ zones: [] }),
  })
  const view = renderPage()

  expect(await view.findByText('never-verified.example')).toBeTruthy()
  expect(view.getByText('confirmed.example')).toBeTruthy()
  expect(view.queryByText('Write access not confirmed')).toBeNull()
  expect(view.queryByText(UNCONFIRMED)).toBeNull()
  api.restore()
})

test('verifying a zone whose write access stays unconfirmed does not announce verified access', async () => {
  let verified = false
  const api = mockApi({
    'GET /dns-providers/4': () => jsonResponse(PROVIDER),
    'GET /dns-providers/4/domains': () =>
      jsonResponse([
        zone({ verified, verified_at: null, zone_access_ok: null }),
      ]),
    'GET /dns-providers/4/zones': () => jsonResponse({ zones: [] }),
    'POST /dns-providers/4/domains/example.com/verify': () => {
      verified = true
      return jsonResponse(zone({ verified: true, zone_access_ok: null }))
    },
  })
  const view = renderPage()

  fireEvent.click(await view.findByRole('button', { name: 'Verify' }))

  expect(await view.findByText('Zone found')).toBeTruthy()
  expect(view.queryByText('Zone access verified')).toBeNull()
  // Once in the toast, once on the zone's row after it reloads.
  await waitFor(() => expect(view.getAllByText(UNCONFIRMED).length).toBe(2))
  api.restore()
})

test('a connection test that fails reloads the provider, so its new last error shows', async () => {
  let tested = false
  const api = mockApi({
    'GET /dns-providers/4': () =>
      jsonResponse({
        ...PROVIDER,
        last_error: tested
          ? 'Invalid credentials: the provider rejected the token'
          : null,
      }),
    'GET /dns-providers/4/domains': () => jsonResponse([]),
    'GET /dns-providers/4/zones': () => jsonResponse({ zones: [] }),
    'POST /dns-providers/4/test': () => {
      tested = true
      return jsonResponse(
        {
          title: 'Invalid Credentials',
          detail: 'Invalid credentials: the provider rejected the token',
        },
        400
      )
    },
  })
  const view = renderPage()
  const providerFetches = () =>
    api.calls.filter((c) => c.method === 'GET' && c.path === '/dns-providers/4')
      .length

  fireEvent.click(await view.findByRole('button', { name: /Test connection/ }))

  expect(await view.findByText('Connection test failed')).toBeTruthy()
  await waitFor(() => expect(providerFetches()).toBe(2))
  expect(await view.findByText('Last error')).toBeTruthy()
  expect(view.getByText('Active — error')).toBeTruthy()
  api.restore()
})
