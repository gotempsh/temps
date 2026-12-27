// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { Toaster, toast } from 'sonner'
import { client as apiClient } from '@/api/client/client.gen'
import type {
  AccountEmailSetupResponse,
  NotificationProviderResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { restoreApiClient } from '@/test/api-client'
import { ProvidersManagement } from './ProvidersManagement'

const originalConfig = apiClient.getConfig()

afterEach(() => {
  toast.dismiss()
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

function provider(
  id: number,
  overrides: Partial<NotificationProviderResponse> = {}
): NotificationProviderResponse {
  return {
    id,
    name: `Team hook ${id}`,
    provider_type: 'webhook',
    config: { url: '***' },
    enabled: true,
    use_for_account_email: false,
    created_at: '2026-12-01T00:00:00Z',
    updated_at: '2026-12-01T00:00:00Z',
    ...overrides,
  }
}

/**
 * A server holding `rows` in list order. The list pages like the real one
 * (default 20 rows, at most 100), and the setup is computed from every row.
 */
function serve(rows: NotificationProviderResponse[]) {
  const listRequests: string[] = []
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = new Request(input, init)
        const url = new URL(request.url)
        if (url.pathname === '/api/notification-providers') {
          listRequests.push(url.search)
          const page = Number(url.searchParams.get('page') ?? 1)
          const size = Math.min(
            Number(url.searchParams.get('page_size') ?? 20),
            100
          )
          return Response.json(rows.slice((page - 1) * size, page * size))
        }
        if (url.pathname === '/api/notification-providers/account-email') {
          const email = rows.filter((row) => row.provider_type === 'email')
          const marked = email.filter((row) => row.use_for_account_email)
          const setup: AccountEmailSetupResponse = {
            configured: marked.some((row) => row.enabled),
            email_providers: email.length,
            marked_providers: marked.map(({ id, name, enabled }) => ({
              id,
              name,
              enabled,
            })),
            setup_path: '/settings/notifications',
          }
          return Response.json(setup)
        }
        const match = url.pathname.match(
          /^\/api\/notification-providers\/(\d+)$/
        )
        if (request.method === 'PUT' && match) {
          const index = rows.findIndex((row) => row.id === Number(match[1]))
          rows[index] = {
            ...rows[index],
            ...((await request.json()) as Partial<NotificationProviderResponse>),
          }
          return Response.json(rows[index])
        }
        return Response.json(
          { title: 'Not Found', status: 404, detail: url.pathname },
          { status: 404 }
        )
      },
      { preconnect: fetch.preconnect }
    ),
  })
  return listRequests
}

function show() {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  })
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/notifications']}>
        <AuthContext.Provider
          value={{
            user: admin,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <ProvidersManagement />
          <Toaster />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a marked SMTP provider beyond the first page counts and keeps its switch', async () => {
  const rows = Array.from({ length: 20 }, (_, index) => provider(index + 1))
  rows.push(
    provider(21, {
      name: 'Account SMTP',
      provider_type: 'email',
      config: { from_address: 'accounts@example.com' },
      use_for_account_email: true,
    })
  )
  serve(rows)
  const view = show()

  const toggle = await view.findByRole('switch', {
    name: 'Use Account SMTP for account emails',
  })
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(view.getByRole('switch', { name: 'Enable Account SMTP' })).toBeTruthy()
  // The setup was read too, and it says account emails are sent.
  await waitFor(() =>
    expect(view.queryByText(/No provider is set for account emails/)).toBeNull()
  )
  expect(view.queryByText(/Add an email provider/)).toBeNull()
})

test('every page of providers is read until a short page', async () => {
  const rows = Array.from({ length: 230 }, (_, index) => provider(index + 1))
  const listRequests = serve(rows)
  const view = show()

  expect(
    await view.findByRole('switch', { name: 'Enable Team hook 230' })
  ).toBeTruthy()
  expect(view.getAllByRole('listitem').length).toBe(230)
  expect(listRequests).toEqual([
    '?page=1&page_size=100',
    '?page=2&page_size=100',
    '?page=3&page_size=100',
  ])
})

test('marking a disabled provider says it must be enabled to send mail', async () => {
  serve([
    provider(3, {
      name: 'Account SMTP',
      provider_type: 'email',
      config: { from_address: 'accounts@example.com' },
      enabled: false,
    }),
  ])
  const view = show()
  const toggle = await view.findByRole('switch', {
    name: 'Use Account SMTP for account emails',
  })
  await view.findByText(/No provider is set for account emails/)

  fireEvent.click(toggle)

  const message =
    'Account SMTP is marked for account emails but is disabled. Enable it to send password reset and verification emails.'
  // The toast, the row and the notice all say the step left is enabling it.
  await waitFor(() => expect(view.getAllByText(message).length).toBe(3))
  expect(view.getByText('The account email provider is disabled')).toBeTruthy()
  expect(view.queryByText(/now sends password reset/)).toBeNull()
  expect(view.queryByText(/No provider is set for account emails/)).toBeNull()
})

test('marking an enabled provider says it now sends account emails', async () => {
  serve([
    provider(3, {
      name: 'Account SMTP',
      provider_type: 'email',
      config: { from_address: 'accounts@example.com' },
    }),
  ])
  const view = show()
  const toggle = await view.findByRole('switch', {
    name: 'Use Account SMTP for account emails',
  })

  fireEvent.click(toggle)

  expect(
    await view.findByText(
      'Account SMTP now sends password reset and verification emails'
    )
  ).toBeTruthy()
  await waitFor(() =>
    expect(view.queryByText(/No provider is set for account emails/)).toBeNull()
  )
})

test('a late reply from one switch does not undo the other switch', async () => {
  // The server applies each change at once but holds the reply to the mark.
  const state = provider(3, {
    name: 'Account SMTP',
    provider_type: 'email',
    config: { from_address: 'accounts@example.com' },
    enabled: false,
  })
  let releaseMark: (() => void) | undefined
  let listFails = false
  const lists: string[] = []
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request = new Request(input, init)
        const url = new URL(request.url)
        if (url.pathname === '/api/notification-providers') {
          lists.push(listFails ? 'failed' : 'ok')
          if (listFails) {
            return Response.json(
              { title: 'Internal Server Error', status: 500, detail: 'down' },
              { status: 500 }
            )
          }
          return Response.json([{ ...state }])
        }
        if (url.pathname === '/api/notification-providers/account-email') {
          return Response.json({
            configured: state.enabled && state.use_for_account_email,
            email_providers: 1,
            marked_providers: state.use_for_account_email
              ? [{ id: 3, name: state.name, enabled: state.enabled }]
              : [],
            setup_path: '/settings/notifications',
          })
        }
        if (
          request.method === 'PUT' &&
          url.pathname === '/api/notification-providers/3'
        ) {
          const body = (await request.json()) as Partial<typeof state>
          Object.assign(state, body)
          const reply = Response.json({ ...state })
          if (body.use_for_account_email === undefined) return reply
          // The mark's reply carries the state at that moment: not enabled.
          await new Promise<void>((resolve) => (releaseMark = resolve))
          return reply
        }
        return Response.json(
          { title: 'Not Found', status: 404, detail: url.pathname },
          { status: 404 }
        )
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const view = show()
  const mark = await view.findByRole('switch', {
    name: 'Use Account SMTP for account emails',
  })
  const enable = view.getByRole('switch', { name: 'Enable Account SMTP' })

  fireEvent.click(mark) // sent; its reply is held
  await waitFor(() => expect(releaseMark).toBeDefined())
  fireEvent.click(enable) // sent and answered
  await waitFor(() => expect(enable.getAttribute('aria-checked')).toBe('true'))
  await waitFor(() => expect(lists).toEqual(['ok', 'ok'])) // the list re-read

  listFails = true
  releaseMark?.() // the late mark reply says enabled=false
  await waitFor(() =>
    expect(view.getByText('Notification providers unavailable')).toBeTruthy()
  )
  expect(lists).toEqual(['ok', 'ok', 'failed'])

  // Both saved values stay on screen.
  expect(mark.getAttribute('aria-checked')).toBe('true')
  expect(enable.getAttribute('aria-checked')).toBe('true')
  // No toast, row or notice asks to enable a provider that is enabled.
  expect(
    view.queryByText(/is marked for account emails but is disabled/)
  ).toBeNull()
  expect(
    view.getByText(
      'Account SMTP now sends password reset and verification emails'
    )
  ).toBeTruthy()
})
