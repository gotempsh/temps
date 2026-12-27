// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import {
  emailStatusOptions,
  emailStatusQueryKey,
  getNotificationProviderQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { client as apiClient } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import type {
  NotificationProviderResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext-components'
import { EditNotificationProvider } from './EditNotificationProvider'

const originalConfig = apiClient.getConfig()

afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

function provider(
  overrides: Partial<NotificationProviderResponse> = {}
): NotificationProviderResponse {
  return {
    id: 3,
    name: 'Account SMTP',
    provider_type: 'email',
    config: { from_address: 'accounts@example.com' },
    enabled: true,
    use_for_account_email: true,
    created_at: '2026-12-01T00:00:00Z',
    updated_at: '2026-12-01T00:00:00Z',
    ...overrides,
  }
}

function show(role: string, row: NotificationProviderResponse) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(
    getNotificationProviderQueryKey({ path: { id: row.id } }),
    row
  )
  const user: UserResponse = {
    id: 1,
    name: 'Operator',
    username: 'operator',
    avatar_url: '',
    mfa_enabled: false,
    role,
  }
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/settings/notifications/${row.id}`]}>
        <AuthContext.Provider
          value={{
            user,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <BreadcrumbProvider>
            <Routes>
              <Route
                path="/settings/notifications/:id"
                element={<EditNotificationProvider />}
              />
            </Routes>
          </BreadcrumbProvider>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a member opening an email provider gets a read-only page, not a form that fails on save', () => {
  const view = show('user', provider())
  expect(
    view.getByText(/Only administrators can change email providers/)
  ).toBeTruthy()
  expect(view.getByText('accounts@example.com')).toBeTruthy()
  expect(view.queryByRole('button', { name: /Test/ })).toBeNull()
  expect(view.queryByRole('button', { name: /Delete/ })).toBeNull()
  expect(view.queryByRole('button', { name: /Save|Update/ })).toBeNull()
})

test('a member still edits other provider types, without a Delete they cannot use', () => {
  const view = show(
    'user',
    provider({
      id: 4,
      name: 'Team webhook',
      provider_type: 'webhook',
      config: { url: 'https://hooks.example.com/x' },
      use_for_account_email: false,
    })
  )
  expect(
    view.queryByText(/Only administrators can change email providers/)
  ).toBeNull()
  expect(view.getByRole('button', { name: /Test/ })).toBeTruthy()
  expect(view.queryByRole('button', { name: /Delete/ })).toBeNull()
})

test('an administrator gets the full edit page for an email provider', () => {
  const view = show('admin', provider())
  expect(
    view.queryByText(/Only administrators can change email providers/)
  ).toBeNull()
  expect(view.getByRole('button', { name: /Test/ })).toBeTruthy()
  expect(view.getByRole('button', { name: /Delete/ })).toBeTruthy()
})

/** Shows what the app-wide email status says, as the admin banner reads it. */
function EmailStatusProbe() {
  const { data } = useQuery(emailStatusOptions())
  return (
    <output aria-label="account email status">
      {data?.account_email.status}
    </output>
  )
}

test('deleting a provider on its page refreshes the email status the banner reads', async () => {
  // The provider was the only one marked for account emails: once it is
  // gone, the server reports account emails as not set up.
  const requests: string[] = []
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = new Request(input, init)
        const path = new URL(request.url).pathname
        requests.push(`${request.method} ${path}`)
        if (request.method === 'DELETE')
          return new Response(null, { status: 204 })
        if (path === '/api/auth/email-status') {
          return Response.json({
            email_configured: false,
            password_reset_available: false,
            account_email: {
              configured: false,
              status: 'not_configured',
              reason: 'No provider is set for account emails',
              setup_path: '/settings/notifications',
            },
            oidc_providers: [],
          })
        }
        return Response.json([])
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, staleTime: Infinity },
      mutations: { retry: false },
    },
  })
  // Built after `setConfig`: the keys carry the base URL.
  const row = provider()
  client.setQueryData(
    getNotificationProviderQueryKey({ path: { id: row.id } }),
    row
  )
  client.setQueryData(emailStatusQueryKey(), {
    email_configured: true,
    password_reset_available: true,
    account_email: { configured: true, status: 'configured' },
    oidc_providers: [],
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/settings/notifications/${row.id}`]}>
        <AuthContext.Provider
          value={{
            user: {
              id: 1,
              name: 'Operator',
              username: 'operator',
              avatar_url: '',
              mfa_enabled: false,
              role: 'admin',
            },
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <BreadcrumbProvider>
            <EmailStatusProbe />
            <Routes>
              <Route
                path="/settings/notifications/:id"
                element={<EditNotificationProvider />}
              />
              <Route
                path="/settings/notifications"
                element={<p>Providers</p>}
              />
            </Routes>
          </BreadcrumbProvider>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  const probe = view.getByLabelText('account email status')
  expect(probe.textContent).toBe('configured')

  fireEvent.click(view.getByRole('button', { name: /Delete/ }))
  fireEvent.click(await view.findByRole('button', { name: 'Delete provider' }))

  await waitFor(() => expect(probe.textContent).toBe('not_configured'))
  expect(requests).toContain('DELETE /api/notification-providers/3')
  expect(requests).toContain('GET /api/auth/email-status')
})
