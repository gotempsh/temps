// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import type { ExternalServiceInfo } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EditServiceDialog } from './EditServiceDialog'

installBrowserWindow()
afterEach(cleanup)

function service(id: number, name: string): ExternalServiceInfo {
  return {
    id,
    name,
    service_type: 'postgres',
    status: 'running',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  } as ExternalServiceInfo
}

// CodeRabbit on #2267: unsaved edits survive a refetch, so the dialog,
// reused for another service (browser Back to another service page), kept
// the first service's edit and would have saved it to the second one.
test('an unsaved edit never carries over to another service', async () => {
  mockApi({
    'GET /external-services/types/postgres/parameters': () =>
      jsonResponse([
        { name: 'max_connections', type: 'string', required: false },
      ]),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const dialog = (target: ExternalServiceInfo, maxConnections: string) => (
    <QueryClientProvider client={client}>
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={target}
        currentParameters={{ max_connections: maxConnections }}
        onSuccess={() => {}}
      />
    </QueryClientProvider>
  )

  const { rerender } = render(dialog(service(1, 'orders-db'), '100'))
  const first = await screen.findByLabelText('max_connections')
  await waitFor(() => expect((first as HTMLInputElement).value).toBe('100'))
  fireEvent.change(first, { target: { value: '250' } })
  expect((first as HTMLInputElement).value).toBe('250')

  rerender(dialog(service(2, 'billing-db'), '300'))
  await waitFor(() =>
    expect(
      (screen.getByLabelText('max_connections') as HTMLInputElement).value
    ).toBe('300')
  )
})

function openEditor(
  target: ExternalServiceInfo,
  properties: Record<string, object>,
  currentParameters: Record<string, string>
) {
  mockApi({
    [`GET /external-services/types/${target.service_type}/parameters`]: () =>
      jsonResponse({ properties }),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={target}
        currentParameters={currentParameters}
        onSuccess={() => {}}
      />
    </QueryClientProvider>
  )
}
const text = { type: 'string' }
const env = { type: 'object', additionalProperties: { type: 'string' } }

test('a service on a worker node offers only settings that keep its container', async () => {
  openEditor(
    { ...service(3, 'orders-db'), node_id: 4 },
    { port: text, docker_image: text, ssl_mode: text, env },
    { port: '5432', docker_image: 'postgres:18', ssl_mode: 'disable' }
  )
  await screen.findByLabelText('ssl_mode')
  expect(screen.queryByLabelText('port')).toBeNull()
  expect(screen.queryByText('docker_image')).toBeNull()
  expect(screen.getByText(/runs on a worker node, where Temps/)).toBeTruthy()
  expect(
    (
      screen.getByLabelText(
        'Container environment overrides'
      ) as HTMLTextAreaElement
    ).disabled
  ).toBe(true)
  expect(screen.getByRole('button', { name: 'Save' })).toBeTruthy()
})

test('nothing can be saved for a worker service without such settings', async () => {
  openEditor(
    { ...service(5, 'cache'), service_type: 'redis', node_id: 4 },
    { port: text, docker_image: text },
    { port: '6379', docker_image: 'redis:7' }
  )
  await screen.findByText(/runs on a worker node, where Temps/)
  expect(screen.queryByRole('button', { name: 'Save' })).toBeNull()
  expect(screen.queryByLabelText('port')).toBeNull()
})
