// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { emailStatusQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import {
  ACCOUNT_EMAIL_BANNER_DISMISSED_KEY,
  AccountEmailSetupBanner,
} from './AccountEmailSetupBanner'

afterEach(() => {
  cleanup()
  localStorage.clear()
})

function signedIn(role: string): UserResponse {
  return {
    id: 1,
    name: 'Operator',
    username: 'operator',
    avatar_url: '',
    mfa_enabled: false,
    role,
  }
}

function show({
  role = 'admin',
  configured = false,
  checkFailed = false,
  refreshFailed = false,
  path = '/dashboard',
}: {
  role?: string
  configured?: boolean
  checkFailed?: boolean
  /** The last read failed; the answer before it stays cached. */
  refreshFailed?: boolean
  path?: string
} = {}) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(emailStatusQueryKey(), {
    email_configured: true,
    password_reset_available: configured,
    oidc_providers: [],
    account_email: configured
      ? { configured: true, status: 'configured' }
      : checkFailed
        ? {
            configured: false,
            status: 'check_failed',
            reason: 'Could not check whether a provider is set',
          }
        : {
            status: 'not_configured',
            configured: false,
            reason: 'No email provider is marked for account emails',
            setup_path: '/settings/notifications',
          },
  })
  if (refreshFailed) {
    client
      .getQueryCache()
      .find({ queryKey: emailStatusQueryKey() })
      ?.setState({
        status: 'error',
        error: new TypeError('Failed to fetch'),
        fetchStatus: 'idle',
      })
  }
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <AuthContext.Provider
          value={{
            user: signedIn(role),
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <AccountEmailSetupBanner />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('tells an administrator that password reset is off and links the fix', () => {
  const view = show()
  expect(view.getByRole('alert').textContent).toContain(
    'Password reset and email verification are off'
  )
  expect(
    view.getByRole('link', { name: 'Choose provider' }).getAttribute('href')
  ).toBe('/settings/notifications')
})

test('stays hidden once a provider is marked for account emails', () => {
  const view = show({ configured: true })
  expect(view.queryByRole('alert')).toBeNull()
})

test('is not shown to members, who cannot choose the provider', () => {
  const view = show({ role: 'user' })
  expect(view.queryByRole('alert')).toBeNull()
})

test('the notifications settings page keeps its own notice instead', () => {
  const view = show({ path: '/settings/notifications' })
  expect(view.queryByRole('alert')).toBeNull()
})

test('dismissing it keeps it hidden on the next visit', () => {
  let view = show()
  fireEvent.click(
    view.getByRole('button', { name: 'Dismiss account email notice' })
  )
  expect(view.queryByRole('alert')).toBeNull()
  expect(localStorage.getItem(ACCOUNT_EMAIL_BANNER_DISMISSED_KEY)).toBe('1')
  view.unmount()
  view = show()
  expect(view.queryByRole('alert')).toBeNull()
})

test('a failed check offers a retry, not setup advice', () => {
  const view = show({ checkFailed: true })
  const alert = view.getByRole('alert')
  expect(alert.textContent).toContain('Could not check the account email setup')
  expect(alert.textContent).not.toContain(
    'Password reset and email verification are off'
  )
  expect(view.queryByRole('link', { name: 'Choose provider' })).toBeNull()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
})

test('a failed refresh over a cached "off" offers a retry, not the fix', () => {
  const view = show({ refreshFailed: true })
  const alert = view.getByRole('alert')
  expect(alert.textContent).toContain(
    "Couldn't refresh the account email status"
  )
  expect(alert.textContent).not.toContain(
    'Password reset and email verification are off'
  )
  expect(view.queryByRole('link', { name: 'Choose provider' })).toBeNull()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
})

test('a failed refresh over a cached "configured" is not silence', () => {
  const view = show({ configured: true, refreshFailed: true })
  expect(view.getByRole('alert').textContent).toContain(
    "Couldn't refresh the account email status"
  )
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
})

test('a failed refresh is reported on the settings page too', () => {
  const view = show({ path: '/settings/notifications', refreshFailed: true })
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
})
