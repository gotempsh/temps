// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type {
  ProjectCloudTelemetryResponse,
  ProjectResponse,
} from '@/api/client'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import { installBrowserWindow } from '@/test/dom'
import { TelemetrySettings } from './TelemetrySettings'

installBrowserWindow()
const originalConfig = client.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

const settings = {
  project_id: 17,
  write_mode: 'cloud',
  effective_write_mode: 'cloud',
  analytics_write_mode: 'local',
  fidelity: 'queryable',
  attribute_allowlist: ['service.version'],
  cloud_write_mode_available: true,
  dead_lettered_spans: 0,
  delivery_failing: false,
  delivery_gaps: [],
  delivery_gaps_truncated: false,
  gap_windows: [],
  intervals: [],
  queued_spans: 0,
  retrying_spans: 0,
} as unknown as ProjectCloudTelemetryResponse

/** Renders the page against `settings`, recording each saved body. */
function renderSettings() {
  const saved: Array<{ attribute_allowlist?: string[] }> = []
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = input instanceof Request ? input : null
        const url = new URL(request ? request.url : String(input))
        const method = request?.method ?? init?.method ?? 'GET'
        if (!url.pathname.endsWith('/otel/cloud-telemetry/projects/17')) {
          return new Promise<Response>(() => {})
        }
        if (method === 'PATCH') {
          const body = request ? await request.text() : String(init?.body)
          saved.push(JSON.parse(body))
        }
        return new Response(JSON.stringify(settings), {
          headers: { 'Content-Type': 'application/json' },
        })
      },
      { preconnect: fetch.preconnect }
    ),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <TelemetrySettings
          project={{ id: 17, name: 'synthetic' } as ProjectResponse}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return saved
}

test('allowing request paths in Cloud adds url.path and http.target to the allowlist', async () => {
  const saved = renderSettings()
  const toggle = await screen.findByRole('checkbox', {
    name: 'Allow request paths in Cloud',
  })
  fireEvent.click(toggle)
  fireEvent.click(screen.getByRole('button', { name: 'Save changes' }))
  await waitFor(() => expect(saved.length).toBe(1))
  expect(saved[0].attribute_allowlist).toEqual([
    'service.version',
    'url.path',
    'http.target',
  ])
})
