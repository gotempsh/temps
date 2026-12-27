// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { client as apiClient } from '@/api/client/client.gen'
import type {
  NotificationProviderResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { restoreApiClient } from '@/test/api-client'
import { ProvidersManagement } from './ProvidersManagement'
import { allNotificationProvidersOptions } from './provider-queries'

const originalConfig = apiClient.getConfig()

afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

const admin: UserResponse = {
  id: 1,
  name: 'Operator',
  username: 'operator',
  avatar_url: '',
  mfa_enabled: false,
  role: 'admin',
}

function smtp(
  overrides: Partial<NotificationProviderResponse> = {}
): NotificationProviderResponse {
  return {
    id: 3,
    name: 'Account SMTP',
    provider_type: 'email',
    config: { from_address: 'accounts@example.com' },
    enabled: true,
    use_for_account_email: false,
    created_at: '2026-12-01T00:00:00Z',
    updated_at: '2026-12-01T00:00:00Z',
    ...overrides,
  }
}

/**
 * The server saves every change it is sent, and every later read of the
 * provider list fails, as during a short database outage.
 */
function serverThatSavesButCannotList() {
  const writes: Array<Record<string, unknown>> = []
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = new Request(input, init)
        const url = new URL(request.url)
        if (
          request.method === 'PUT' &&
          url.pathname === '/api/notification-providers/3'
        ) {
          const body = (await request.json()) as Record<string, unknown>
          writes.push(body)
          return Response.json(
            smtp(body as Partial<NotificationProviderResponse>)
          )
        }
        if (url.pathname === '/api/notification-providers/account-email') {
          return Response.json({
            configured: false,
            email_providers: 1,
            marked_providers: [],
            setup_path: '/settings/notifications',
          })
        }
        return Response.json(
          {
            title: 'Internal Server Error',
            status: 500,
            detail: 'provider store unavailable',
          },
          { status: 500 }
        )
      },
      { preconnect: fetch.preconnect }
    ),
  })
  return writes
}

function show(
  rows: NotificationProviderResponse[],
  user: UserResponse = admin
) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, staleTime: Infinity },
      mutations: { retry: false },
    },
  })
  // Built after `setConfig`: the key carries the base URL, as the page's.
  client.setQueryData(allNotificationProvidersOptions().queryKey, rows)
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/notifications']}>
        <AuthContext.Provider
          value={{
            user,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <ProvidersManagement />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a saved account-email change stays on screen when the list cannot be refreshed', async () => {
  const writes = serverThatSavesButCannotList()
  const view = show([smtp()])
  const toggle = view.getByRole('switch', {
    name: 'Use Account SMTP for account emails',
  })

  fireEvent.click(toggle)

  await waitFor(() => expect(toggle.getAttribute('aria-checked')).toBe('true'))
  await waitFor(() =>
    expect(view.getByText('Notification providers unavailable')).toBeTruthy()
  )
  expect(view.getByText(/Showing last-known data/)).toBeTruthy()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  expect(writes).toEqual([{ use_for_account_email: true }])

  // The next click undoes the change instead of sending it again.
  fireEvent.click(toggle)
  await waitFor(() => expect(writes.length).toBe(2))
  expect(writes[1]).toEqual({ use_for_account_email: false })
})

test('a saved enable change stays on screen when the list cannot be refreshed', async () => {
  const writes = serverThatSavesButCannotList()
  const view = show([smtp()])
  const toggle = view.getByRole('switch', { name: 'Enable Account SMTP' })

  fireEvent.click(toggle)

  await waitFor(() => expect(toggle.getAttribute('aria-checked')).toBe('false'))
  await waitFor(() =>
    expect(view.getByText('Notification providers unavailable')).toBeTruthy()
  )
  expect(writes).toEqual([{ name: 'Account SMTP', enabled: false }])
})

test('a member gets no Delete in the actions menu of a provider they may change', async () => {
  serverThatSavesButCannotList()
  const view = show(
    [
      smtp({
        id: 4,
        name: 'Team Slack',
        provider_type: 'slack',
        config: { channel: '#ops' },
      }),
    ],
    { ...admin, role: 'user' }
  )
  const trigger = view.getByRole('button', { name: 'Actions for Team Slack' })
  fireEvent.pointerDown(trigger, { button: 0, ctrlKey: false })
  await waitFor(() =>
    expect(view.getByRole('menuitem', { name: 'Edit' })).toBeTruthy()
  )
  expect(view.getByRole('menuitem', { name: 'Test' })).toBeTruthy()
  expect(view.queryByRole('menuitem', { name: 'Delete' })).toBeNull()
})
