// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { emailStatusQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { EmailStatusResponse } from '@/api/client/types.gen'
import { ForgotPassword } from './ForgotPassword'

afterEach(() => cleanup())

function show(accountEmail: EmailStatusResponse['account_email']) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(emailStatusQueryKey(), {
    email_configured: true,
    password_reset_available: accountEmail.configured,
    account_email: accountEmail,
    oidc_providers: [],
  } satisfies EmailStatusResponse)
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/forgot-password']}>
        <ForgotPassword />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a failed check keeps the form usable and offers a retry', () => {
  const view = show({
    configured: false,
    status: 'check_failed',
    reason: 'Could not check whether a provider is set for account emails.',
  })
  expect(view.getByText('Could not check password reset')).toBeTruthy()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  expect(view.queryByText('Password reset unavailable')).toBeNull()
  const submit = view.getByRole('button', { name: /reset link/i })
  expect(submit.hasAttribute('disabled')).toBe(false)
})

test('a missing setup says reset is unavailable and disables the form', () => {
  const view = show({
    configured: false,
    status: 'not_configured',
    reason: 'No provider is set for account emails',
    setup_path: '/settings/notifications',
  })
  expect(view.getByText('Password reset unavailable')).toBeTruthy()
  expect(view.queryByText('Could not check password reset')).toBeNull()
  const submit = view.getByRole('button', { name: /reset link/i })
  expect(submit.hasAttribute('disabled')).toBe(true)
})
