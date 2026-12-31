// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SignedIn } from '@/test/signed-in'
import { EmailDomainsManagement } from './EmailDomainsManagement'

installBrowserWindow()
afterEach(cleanup)

function markup(client: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <EmailDomainsManagement />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('email domains without a provider links directly to provider setup', () => {
  const client = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  })
  client.setQueryData(['email-providers'], [])
  client.setQueryData(['email-domains'], [])
  const html = markup(client)
  expect(html).toContain('Connect a provider')
  expect(html).toContain('href="/email/providers/new"')
  expect(html).not.toContain('href="/email/domains/new"')
  client.clear()
})

for (const failedKey of ['email-providers', 'email-domains']) {
  test(`${failedKey} lookup failure does not claim configuration is missing`, () => {
    const client = new QueryClient({
      defaultOptions: {
        queries: { staleTime: Infinity, retry: false, retryOnMount: false },
      },
    })
    client.setQueryData(
      [failedKey === 'email-providers' ? 'email-domains' : 'email-providers'],
      []
    )
    client
      .getQueryCache()
      .build(client, { queryKey: [failedKey] })
      .setState({
        status: 'error',
        error: new TypeError('Failed to fetch'),
        fetchStatus: 'idle',
      })
    const html = markup(client)
    expect(html).toContain('Email data unavailable')
    expect(html).toContain('Retry email data')
    expect(html).not.toContain('No domains yet')
    client.clear()
  })
}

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

function smtpDomain(id: number, status: string, needs_review: boolean) {
  return {
    id,
    domain: `mail${id}.example.com`,
    status,
    needs_review,
    provider_id: 5,
    created_at: '2026-10-12T00:00:00Z',
    updated_at: '2026-10-12T00:00:00Z',
  }
}

function renderDomains(role: string, domains: unknown[]) {
  const api = mockApi({
    'GET /email-providers': () => jsonResponse([RELAY]),
    'GET /email-domains': () => jsonResponse(domains),
    'POST /email-domains/7/verify': () => {
      domains.splice(0, domains.length, smtpDomain(7, 'verified', false))
      return jsonResponse({ domain: domains[0], dns_records: [] })
    },
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <SignedIn role={role}>
        <MemoryRouter>
          <EmailDomainsManagement />
        </MemoryRouter>
      </SignedIn>
    </QueryClientProvider>
  )
  return { api, view }
}

test('an administrator confirms an SMTP domain that needs review', async () => {
  const { api, view } = renderDomains('admin', [
    smtpDomain(7, 'verified', true),
  ])
  await view.findByText('One sender domain needs review')
  // Nothing is paused meanwhile, and the notice says so.
  expect(view.getByText('Sending enabled')).toBeTruthy()
  expect(view.getByText(/It keeps sending until then/)).toBeTruthy()

  fireEvent.click(view.getByRole('button', { name: 'Confirm' }))
  await waitFor(() =>
    expect(api.called('POST', '/email-domains/7/verify')).toBe(true)
  )
  await waitFor(() =>
    expect(view.queryByText('One sender domain needs review')).toBeNull()
  )
  api.restore()
})

test('anyone else sees the notice and who can act on it', async () => {
  const { api, view } = renderDomains('user', [
    smtpDomain(7, 'verified', true),
    smtpDomain(8, 'pending', false),
  ])
  await view.findByText('One sender domain needs review')
  expect(
    view.getByText(/An instance administrator can confirm it/)
  ).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Confirm' })).toBeNull()
  expect(view.queryByRole('button', { name: 'Enable sending' })).toBeNull()
  api.restore()
})

test('several SMTP domains to review are listed in one notice', async () => {
  const { api, view } = renderDomains('admin', [
    smtpDomain(7, 'verified', true),
    smtpDomain(9, 'verified', true),
  ])
  await view.findByText('2 sender domains need review')
  expect(view.getByText(/They keep sending until then/)).toBeTruthy()
  expect(view.getAllByRole('button', { name: 'Confirm' })).toHaveLength(2)
  api.restore()
})

test('no notice without a domain to review, and administrators enable sending', async () => {
  const { api, view } = renderDomains('platform_admin', [
    smtpDomain(8, 'pending', false),
  ])
  await view.findByRole('button', { name: 'Enable sending' })
  expect(view.queryByText(/needs? review/)).toBeNull()
  api.restore()
})
