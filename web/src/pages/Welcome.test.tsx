// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { Welcome } from './Welcome'

installBrowserWindow()
afterEach(cleanup)

const user = (role: string): UserResponse => ({
  id: 3,
  name: 'Example User',
  username: 'example',
  avatar_url: '',
  mfa_enabled: false,
  role,
})

test('a non-admin on /welcome is told setup is for administrators, not left loading', () => {
  const api = mockApi({})
  try {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={['/welcome']}>
          <AuthContext.Provider
            value={{
              user: user('user'),
              isLoading: false,
              error: null,
              logout: async () => {},
              refetch: () => {},
            }}
          >
            <BreadcrumbProvider>
              <Welcome />
            </BreadcrumbProvider>
          </AuthContext.Provider>
        </MemoryRouter>
      </QueryClientProvider>
    )
    expect(view.queryByRole('status', { name: 'Loading setup' })).toBeNull()
    expect(view.getByRole('note').textContent).toContain(
      'Only administrators can set up this install.'
    )
    // Skip setup is an administrator's write; it is not offered.
    expect(view.queryByRole('button', { name: 'Skip setup' })).toBeNull()
    // Nothing is asked of the server on the administrator's behalf.
    expect(api.calls).toEqual([])
  } finally {
    api.restore()
  }
})

test('the reach step waits for the settings, and starts from the domain they serve', async () => {
  let answerSettings: (response: Response) => void = () => {}
  const api = mockApi({
    'GET /settings/onboarding': () => jsonResponse({ done: [], later: [] }),
    'GET /platform/host-facts': () =>
      jsonResponse({
        public_ip: '203.0.113.7',
        inbound: { checked: false },
        tailscale: { running: false },
      }),
    'GET /settings': () =>
      new Promise<Response>((resolve) => {
        answerSettings = resolve
      }),
  })
  try {
    const view = render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <MemoryRouter initialEntries={['/welcome?step=reach']}>
          <AuthContext.Provider
            value={{
              user: user('admin'),
              isLoading: false,
              error: null,
              logout: async () => {},
              refetch: () => {},
            }}
          >
            <BreadcrumbProvider>
              <Welcome />
            </BreadcrumbProvider>
          </AuthContext.Provider>
        </MemoryRouter>
      </QueryClientProvider>
    )
    await view.findByRole('status', { name: 'Reading this machine' })
    await waitFor(() =>
      expect(api.calls).toContainEqual({ method: 'GET', path: '/settings' })
    )
    expect(view.queryByText('Who should reach your apps?')).toBeNull()
    answerSettings(
      jsonResponse({
        preview_domain: '203-0-113-7.sslip.io',
        on_demand_tls: { enabled: true },
      })
    )
    await view.findByText('Who should reach your apps?')
    fireEvent.click(view.getByRole('button', { name: 'Continue' }))
    expect(
      view
        .getByRole('radio', { name: /Open ports 80 and 443/ })
        .getAttribute('aria-checked')
    ).toBe('true')
  } finally {
    api.restore()
  }
})
