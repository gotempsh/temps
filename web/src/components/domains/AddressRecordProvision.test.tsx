// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { AddressRecordPlan } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AddressRecordProvision } from './AddressRecordProvision'

installBrowserWindow()
afterEach(cleanup)

const PLAN_PATH = 'GET /domains/55/address-record'
const CREATE_PATH = 'POST /domains/55/address-record'

const ready: AddressRecordPlan = {
  domain_id: 55,
  name: 'app.example.com',
  record_type: 'A',
  value: '203.0.113.10',
  availability: 'ready',
  reason: null,
  setup_path: null,
  provider: { id: 7, name: 'Cloudflare', provider_type: 'cloudflare' },
  zone: 'example.com',
  record_scope: [],
  proxy: {
    supported: true,
    default_proxied: false,
    note: 'Let’s Encrypt checks the HTTP-01 challenge over plain HTTP on port 80.',
  },
}

function renderCard(routes: Parameters<typeof mockApi>[0], canManage = true) {
  const api = mockApi(routes)
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AddressRecordProvision domainId={55} canManage={canManage} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { api, view }
}

test('while the plan loads it shows a placeholder, not a spinner or nothing', () => {
  const { view } = renderCard({ [PLAN_PATH]: () => new Promise(() => {}) })
  expect(
    view.getByRole('status', { name: 'Checking DNS providers' })
  ).toBeTruthy()
  expect(view.getByText('Create the A record with a DNS provider')).toBeTruthy()
})

test('a ready plan names the provider and writes a DNS-only record by default', async () => {
  let body: unknown
  const { api, view } = renderCard({
    [PLAN_PATH]: () => jsonResponse(ready),
    [CREATE_PATH]: async (request) => {
      body = await request.json()
      return jsonResponse({
        name: 'app.example.com',
        record_type: 'A',
        value: '203.0.113.10',
        proxied: false,
        provider: ready.provider,
        zone: 'example.com',
      })
    },
  })

  expect(
    await view.findByText('Create this A record with Cloudflare')
  ).toBeTruthy()
  expect(
    view.getByText('In zone example.com, pointing at 203.0.113.10.')
  ).toBeTruthy()
  expect(view.getByText(/plain HTTP on port 80/)).toBeTruthy()

  fireEvent.click(view.getByRole('button', { name: /Create record/ }))

  await waitFor(() =>
    expect(api.called('POST', '/domains/55/address-record')).toBe(true)
  )
  expect(body).toEqual({ proxied: false })
  expect(await view.findByText(/Created A app\.example\.com/)).toBeTruthy()
})

test('switching the proxy on sends a proxied request', async () => {
  let body: unknown
  const { view } = renderCard({
    [PLAN_PATH]: () => jsonResponse(ready),
    [CREATE_PATH]: async (request) => {
      body = await request.json()
      return jsonResponse({
        name: 'app.example.com',
        record_type: 'A',
        value: '203.0.113.10',
        proxied: true,
        provider: ready.provider,
        zone: 'example.com',
      })
    },
  })

  fireEvent.click(await view.findByRole('switch'))
  fireEvent.click(view.getByRole('button', { name: /Create record/ }))

  await waitFor(() => expect(body).toEqual({ proxied: true }))
})

test('a proxy choice is not carried over to another provider after a refresh', async () => {
  const bodies: unknown[] = []
  let plans = 0
  const created = {
    name: 'app.example.com',
    record_type: 'A',
    value: '203.0.113.10',
    proxied: false,
    provider: ready.provider,
    zone: 'example.com',
  }
  const { view } = renderCard({
    // After the first create the zone has moved to another provider.
    [PLAN_PATH]: () =>
      jsonResponse(
        plans++ === 0
          ? ready
          : {
              ...ready,
              provider: {
                id: 8,
                name: 'Other CDN',
                provider_type: 'cloudflare',
              },
            }
      ),
    [CREATE_PATH]: async (request) => {
      bodies.push(await request.json())
      return jsonResponse(created)
    },
  })

  fireEvent.click(await view.findByRole('switch'))
  fireEvent.click(view.getByRole('button', { name: /Create record/ }))
  await waitFor(() => expect(bodies).toEqual([{ proxied: true }]))

  await view.findByText(/Proxied through Other CDN/)
  expect(view.getByRole('switch').getAttribute('aria-checked')).toBe('false')
  fireEvent.click(view.getByRole('button', { name: /Create record/ }))
  await waitFor(() =>
    expect(bodies).toEqual([{ proxied: true }, { proxied: false }])
  )
})

test('a provider that cannot write one record says so and offers no create', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () =>
      jsonResponse({
        ...ready,
        provider: { id: 9, name: 'Example DNS', provider_type: 'namecheap' },
        availability: 'provider_cannot_write',
        reason:
          "DNS provider 'Example DNS' cannot write the A record for app.example.com in zone example.com: its API can only rewrite the whole zone.",
        proxy: { supported: false, default_proxied: false, note: null },
      }),
  })

  expect(await view.findByText(/can only rewrite the whole zone/)).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'DNS providers' }).getAttribute('href')
  ).toBe('/dns-providers')
  expect(view.queryByRole('button', { name: /Create record/ })).toBeNull()
  expect(view.queryByRole('switch')).toBeNull()
})

test('a record Temps does not own is refused with the record and its value', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () => jsonResponse(ready),
    [CREATE_PATH]: () =>
      jsonResponse(
        {
          title: 'Record Conflict',
          detail:
            "DNS record conflict for A 'app' in zone example.com: an existing record with this name (198.51.100.7) is not managed by temps",
          status: 409,
        },
        409
      ),
  })

  fireEvent.click(await view.findByRole('button', { name: /Create record/ }))

  const alert = await view.findByRole('alert')
  expect(alert.textContent).toContain("A 'app'")
  expect(alert.textContent).toContain('198.51.100.7')
})

test('a name outside the provider scope offers the manual record and the setting', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () =>
      jsonResponse({
        ...ready,
        name: 'evilapps.example.com',
        availability: 'outside_scope',
        reason:
          "DNS provider 'Cloudflare' may only manage records under apps.example.com; refusing to create 'evilapps.example.com' in zone example.com.",
        setup_path: '/dns-providers/7',
        record_scope: ['apps.example.com'],
      }),
  })

  expect(
    await view.findByText(/may only manage records under apps\.example\.com/)
  ).toBeTruthy()
  expect(
    view.getByText(/Add the record above at your DNS host instead/)
  ).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Provider settings' }).getAttribute('href')
  ).toBe('/dns-providers/7')
  expect(view.queryByRole('button', { name: /Create record/ })).toBeNull()
})

test('without a DNS provider it links to add one instead of hiding', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () =>
      jsonResponse({
        ...ready,
        availability: 'no_provider',
        provider: null,
        zone: null,
        reason: 'No DNS provider is configured',
        setup_path: '/dns-providers',
      }),
  })

  expect(await view.findByText(/No DNS provider is configured/)).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Add DNS provider' }).getAttribute('href')
  ).toBe('/dns-providers')
})

test('when no provider manages the zone it says which zones were looked for', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () =>
      jsonResponse({
        ...ready,
        name: 'app.apps.example.com',
        availability: 'no_zone',
        provider: null,
        zone: null,
        reason:
          'No DNS provider manages a zone containing app.apps.example.com (looked for app.apps.example.com, apps.example.com, example.com).',
        setup_path: '/dns-providers',
      }),
  })

  expect(
    await view.findByText(
      /looked for app\.apps\.example\.com, apps\.example\.com, example\.com/
    )
  ).toBeTruthy()
  expect(view.getByRole('link', { name: 'DNS providers' })).toBeTruthy()
})

test('a failed plan says so and retries', async () => {
  let attempts = 0
  const { view } = renderCard({
    [PLAN_PATH]: () => {
      attempts += 1
      return attempts === 1
        ? jsonResponse(
            {
              title: 'Internal Server Error',
              detail: 'database unavailable',
              status: 500,
            },
            500
          )
        : jsonResponse(ready)
    },
  })

  expect((await view.findByRole('alert')).textContent).toContain(
    'database unavailable'
  )
  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  expect(
    await view.findByText('Create this A record with Cloudflare')
  ).toBeTruthy()
})

test('without permission to read DNS providers it says so', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () => jsonResponse({ title: 'Forbidden', status: 403 }, 403),
  })

  expect(await view.findByText(/permission to use DNS providers/)).toBeTruthy()
  expect(view.queryByRole('button', { name: /Create record/ })).toBeNull()
})

test('a user who cannot manage the domain sees the plan but cannot create', async () => {
  const { view } = renderCard({ [PLAN_PATH]: () => jsonResponse(ready) }, false)

  expect(await view.findByText(/You need write access/)).toBeTruthy()
  expect(
    (view.getByRole('button', { name: /Create record/ }) as HTMLButtonElement)
      .disabled
  ).toBe(true)
})

test('a refused create explains the missing permission', async () => {
  const { view } = renderCard({
    [PLAN_PATH]: () => jsonResponse(ready),
    [CREATE_PATH]: () => jsonResponse({ title: 'Forbidden', status: 403 }, 403),
  })

  fireEvent.click(await view.findByRole('button', { name: /Create record/ }))

  expect((await view.findByRole('alert')).textContent).toContain(
    'write access to domains and to DNS providers'
  )
})
