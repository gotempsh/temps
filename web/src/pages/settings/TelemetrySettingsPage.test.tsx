// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { client } from '@/api/client/client.gen'
import type { TelemetryStatusResponse } from '@/api/client/types.gen'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { TelemetrySettingsPage } from './TelemetrySettingsPage'

installBrowserWindow()

const STATUS: TelemetryStatusResponse = {
  admin_preference: true,
  anonymous_id: null,
  can_manage: true,
  default_enabled: true,
  enabled: false,
  endpoint_host: 'telemetry.example.test',
  env_opted_out: false,
  env_var: 'TEMPS_TELEMETRY',
  events: [],
  privacy_doc_url: 'https://docs.example.test/privacy',
  source: 'private_server',
}

const originalFetch = globalThis.fetch
const originalBaseUrl = client.getConfig().baseUrl

beforeEach(() => {
  client.setConfig({ baseUrl: 'http://console.example.test/api' })
})

afterEach(() => {
  cleanup()
  globalThis.fetch = originalFetch
  client.setConfig({ baseUrl: originalBaseUrl })
})

function mount(status: TelemetryStatusResponse) {
  globalThis.fetch = (async () =>
    new Response(JSON.stringify(status), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    })) as unknown as typeof fetch
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <BreadcrumbProvider>
          <TelemetrySettingsPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a private server says nothing is sent and links to the setting', async () => {
  const view = mount(STATUS)
  expect(await view.findByText('Stopped: this server is private')).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Outgoing connections' })
  ).toHaveProperty('pathname', '/settings/outbound')
  expect(view.getByText(/Nothing is sent until then/)).toBeTruthy()
})

test('another reason does not name the private server setting', async () => {
  const view = mount({ ...STATUS, enabled: true, source: 'default' })
  expect(await view.findByText(/Every change is recorded/)).toBeTruthy()
  expect(view.queryByText('Stopped: this server is private')).toBeNull()
})
