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

// A port the server saved but could not bind (409 "Host Port Not Applied")
// is the stored value: typing the previous port back must send it, or the
// server would retry the port the user just reverted.
test('a port saved but not applied can be set back from the open dialog', async () => {
  const sent: Array<Record<string, unknown>> = []
  let attempt = 0
  mockApi({
    'GET /external-services/types/redis/parameters': () =>
      jsonResponse([{ name: 'port', type: 'string', required: false }]),
    'PUT /external-services/7': async (request) => {
      const body = (await request.json()) as {
        parameters: Record<string, unknown>
      }
      sent.push(body.parameters)
      attempt += 1
      return attempt === 1
        ? jsonResponse(
            {
              type: 'about:blank',
              title: 'Host Port Not Applied',
              status: 409,
              detail: 'The edited host port of service cache was not applied',
            },
            409
          )
        : jsonResponse({ ...service(7, 'cache'), service_type: 'redis' })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  let refetched = 0
  render(
    <QueryClientProvider client={client}>
      <EditServiceDialog
        open
        onOpenChange={() => {}}
        service={{ ...service(7, 'cache'), service_type: 'redis' }}
        currentParameters={{ port: '6379' }}
        onSuccess={() => {}}
        onSavedNotApplied={() => {
          refetched += 1
        }}
      />
    </QueryClientProvider>
  )

  const port = (await screen.findByLabelText('port')) as HTMLInputElement
  await waitFor(() => expect(port.value).toBe('6379'))
  fireEvent.change(port, { target: { value: '6390' } })
  fireEvent.click(await screen.findByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toEqual({ port: '6390' })
  await waitFor(() => expect(refetched).toBe(1))

  fireEvent.change(port, { target: { value: '6379' } })
  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual({ port: '6379' })
})
