// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installPasskeySupport } from '@/test/passkey-support'
import { MfaVerify } from './MfaVerify'

installBrowserWindow()
afterEach(cleanup)

function page(entry: string, client = new QueryClient()) {
  return (
    <QueryClientProvider client={client}>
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
          <Routes>
            <Route path="/mfa-verify" element={<MfaVerify />} />
            <Route path="/" element={<p>Sign in to Temps</p>} />
          </Routes>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const CODE_ONLY = {
  totp: true,
  passkey: false,
  recovery_code: true,
  passkey_unavailable_reason: null,
}

test('a second-factor step asks for a code and sets nothing up', async () => {
  const api = mockApi({
    'GET /auth/verify-mfa/methods': () => jsonResponse(CODE_ONLY),
  })
  const view = render(page('/mfa-verify'))
  expect(view.getByText('Two-factor authentication')).toBeTruthy()
  expect(
    view.queryByRole('button', { name: 'Set up authenticator' })
  ).toBeNull()
  expect(
    (view.getByRole('button', { name: 'Verify' }) as HTMLButtonElement).disabled
  ).toBe(false)
  // It only asks which factors the sign-in accepts.
  await waitFor(() =>
    expect(api.called('GET', '/auth/verify-mfa/methods')).toBe(true)
  )
  expect(api.calls).toHaveLength(1)
  expect(view.queryByRole('button', { name: 'Use a passkey' })).toBeNull()
})

test('an account with a passkey is offered it, and the code field stays', async () => {
  const bytes = (...values: number[]) => new Uint8Array(values).buffer
  const restore = installPasskeySupport(async () => ({
    id: 'AQID',
    rawId: bytes(1, 2, 3),
    type: 'public-key',
    response: {
      authenticatorData: bytes(4),
      clientDataJSON: bytes(5),
      signature: bytes(6),
      userHandle: null,
    },
  }))
  let answered: unknown = null
  const api = mockApi({
    'GET /auth/verify-mfa/methods': () =>
      jsonResponse({ ...CODE_ONLY, totp: false, passkey: true }),
    'POST /auth/verify-mfa/passkey/options': () =>
      jsonResponse({
        options: { publicKey: { challenge: 'AAEC', allowCredentials: [] } },
      }),
    'POST /auth/verify-mfa/passkey': async (request) => {
      answered = await request.json()
      return new Response(null, { status: 204 })
    },
  })
  try {
    const view = render(page('/mfa-verify'))
    const usePasskey = await view.findByRole('button', {
      name: 'Use a passkey',
    })
    // No authenticator app on this account: the field takes a recovery code.
    expect(view.getByPlaceholderText('Recovery code')).toBeTruthy()
    expect(view.getByRole('button', { name: 'Verify' })).toBeTruthy()

    fireEvent.click(usePasskey)
    await waitFor(() =>
      expect(api.called('POST', '/auth/verify-mfa/passkey')).toBe(true)
    )
    expect(api.called('POST', '/auth/verify-mfa/passkey/options')).toBe(true)
    expect(answered).toEqual({
      credential: {
        id: 'AQID',
        rawId: 'AQID',
        type: 'public-key',
        response: {
          authenticatorData: 'BA',
          clientDataJSON: 'BQ',
          signature: 'Bg',
          userHandle: null,
        },
        extensions: {},
      },
    })
  } finally {
    restore()
  }
})

test('a browser that cannot use passkeys is shown the code field only', async () => {
  const api = mockApi({
    'GET /auth/verify-mfa/methods': () =>
      jsonResponse({ ...CODE_ONLY, passkey: true }),
  })
  const view = render(page('/mfa-verify'))
  await waitFor(() =>
    expect(api.called('GET', '/auth/verify-mfa/methods')).toBe(true)
  )
  expect(view.queryByRole('button', { name: 'Use a passkey' })).toBeNull()
  expect(view.getByPlaceholderText('000000')).toBeTruthy()
})

test('a failed look-up of the factors says so and offers the passkey once it is retried', async () => {
  const restore = installPasskeySupport(async () => null)
  let asked = 0
  const api = mockApi({
    'GET /auth/verify-mfa/methods': () => {
      asked += 1
      return asked === 1
        ? jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
        : jsonResponse({ ...CODE_ONLY, totp: false, passkey: true })
    },
  })
  try {
    const view = render(page('/mfa-verify'))
    const retry = await view.findByRole('button', { name: 'Try again' })
    // Nothing is known about the account, so its passkey is not offered and
    // the page says why; the code field still takes a code.
    expect(view.getByRole('alert').textContent).toContain(
      'could not check which second factors'
    )
    // Whether a code works is not known either, so it is not promised.
    expect(view.getByRole('alert').textContent).not.toContain(
      'A code still works'
    )
    expect(view.queryByRole('button', { name: 'Use a passkey' })).toBeNull()
    expect(view.getByRole('button', { name: 'Verify' })).toBeTruthy()

    fireEvent.click(retry)
    await view.findByRole('button', { name: 'Use a passkey' })
    expect(view.queryByRole('alert')).toBeNull()
    expect(api.calls).toHaveLength(2)
  } finally {
    restore()
  }
})

test('what an earlier sign-in could use is not applied when the next look-up fails', async () => {
  let asked = 0
  mockApi({
    'GET /auth/verify-mfa/methods': () => {
      asked += 1
      return asked === 1
        ? jsonResponse({
            ...CODE_ONLY,
            totp: false,
            passkey: true,
            recovery_code: false,
          })
        : jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
    },
  })
  // One client for both visits, as in the console.
  const client = new QueryClient()
  const first = render(page('/mfa-verify', client))
  await waitFor(() =>
    expect(first.queryByRole('button', { name: 'Verify' })).toBeNull()
  )
  first.unmount()

  // Another account signs in from the same tab and its look-up fails: the
  // code field is there, and so is the way to ask again.
  const second = render(page('/mfa-verify', client))
  await second.findByRole('button', { name: 'Try again' })
  expect(second.getByRole('button', { name: 'Verify' })).toBeTruthy()
  expect(second.getByPlaceholderText('000000')).toBeTruthy()
})

test('a sign-in that ended before a factor was chosen goes back to the password step', async () => {
  mockApi({
    'GET /auth/verify-mfa/methods': () =>
      jsonResponse(
        {
          title: 'Sign-in Expired',
          status: 401,
          error_code: 'MFA_CHALLENGE_ENDED',
        },
        401
      ),
  })
  const view = render(page('/mfa-verify'))
  await view.findByText('Sign in to Temps')
  expect(view.queryByRole('button', { name: 'Verify' })).toBeNull()
})

test('an account with a passkey and no codes left is not asked for a code', async () => {
  const restore = installPasskeySupport(async () => null)
  mockApi({
    'GET /auth/verify-mfa/methods': () =>
      jsonResponse({
        ...CODE_ONLY,
        totp: false,
        passkey: true,
        recovery_code: false,
      }),
  })
  try {
    const view = render(page('/mfa-verify'))
    await view.findByRole('button', { name: 'Use a passkey' })
    expect(view.getByText('Use your passkey to finish signing in')).toBeTruthy()
    expect(view.queryByRole('button', { name: 'Verify' })).toBeNull()
    expect(view.queryByText('or enter a code instead')).toBeNull()
  } finally {
    restore()
  }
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
  // A first factor is being set up: there are no methods to choose from.
  expect(api.called('GET', '/auth/verify-mfa/methods')).toBe(false)
  expect(
    (view.getByRole('button', { name: 'Verify' }) as HTMLButtonElement).disabled
  ).toBe(false)
})
