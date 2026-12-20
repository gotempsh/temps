// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { MfaVerify } from './MfaVerify'

installBrowserWindow()
afterEach(cleanup)

function page(entry: string) {
  return (
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter initialEntries={[entry]}>
        <AuthContext.Provider
          value={{
            user: null,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <MfaVerify />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a second-factor step asks for a code and sets nothing up', () => {
  const api = mockApi({})
  const view = render(page('/mfa-verify'))
  expect(view.getByText('Two-factor authentication')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Set up authenticator' })).toBeNull()
  expect(
    (view.getByRole('button', { name: 'Verify' }) as HTMLButtonElement)
      .disabled
  ).toBe(false)
  expect(api.calls).toHaveLength(0)
})

test('an enrolment step sets up an authenticator before it takes a code', async () => {
  const api = mockApi({
    'POST /auth/mfa-enrollment': () =>
      jsonResponse({
        qr_code: 'data:image/png;base64,AAAA',
        secret_key: 'EXAMPLESECRETKEY',
        recovery_codes: ['AAAAA-BBBBB'],
      }),
  })
  const view = render(page('/mfa-verify?enroll=1'))
  expect(view.getByText('Set up two-factor authentication')).toBeTruthy()
  const verify = view.getByRole('button', { name: 'Verify' })
  expect((verify as HTMLButtonElement).disabled).toBe(true)

  fireEvent.click(view.getByRole('button', { name: 'Set up authenticator' }))
  await waitFor(() =>
    expect(view.getAllByText('EXAMPLESECRETKEY').length).toBeGreaterThan(0)
  )
  expect(view.getByText('AAAAA-BBBBB')).toBeTruthy()
  expect(api.called('POST', '/auth/mfa-enrollment')).toBe(true)
  expect(
    (view.getByRole('button', { name: 'Verify' }) as HTMLButtonElement)
      .disabled
  ).toBe(false)
})
