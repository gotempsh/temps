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
