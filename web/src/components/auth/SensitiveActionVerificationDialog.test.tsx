// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { getMfaStatusQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installPasskeySupport } from '@/test/passkey-support'
import { SignedInAs } from '@/test/signed-in-as'
import { SensitiveActionVerificationDialog } from './SensitiveActionVerificationDialog'

installBrowserWindow()
afterEach(cleanup)

const AUTHENTICATOR_APP_ONLY = {
  mfa_enabled: true,
  totp_enabled: true,
  passkey_count: 0,
  recovery_codes_remaining: 8,
  passkeys: { configured: true, rp_id: 'console.example.test' },
}

const PASSKEY_ONLY = {
  ...AUTHENTICATOR_APP_ONLY,
  totp_enabled: false,
  passkey_count: 1,
}

function dialog(onVerified: () => void) {
  return (
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <SensitiveActionVerificationDialog
          open
          mfaSetupRequired={false}
          onOpenChange={() => {}}
          onVerified={onVerified}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('an account with only an authenticator app is asked for a code', async () => {
  const api = mockApi({
    'GET /users/me/mfa': () => jsonResponse(AUTHENTICATOR_APP_ONLY),
  })
  const view = render(dialog(() => {}))
  await waitFor(() => expect(api.called('GET', '/users/me/mfa')).toBe(true))
  expect(view.getByLabelText('TOTP or recovery code')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Use a passkey' })).toBeNull()
})

test('a passkey verifies the session without a code', async () => {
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
  let verified = 0
  const api = mockApi({
    'GET /users/me/mfa': () => jsonResponse(PASSKEY_ONLY),
    'POST /auth/step-up/passkey/options': () =>
      jsonResponse({
        options: { publicKey: { challenge: 'AAEC', allowCredentials: [] } },
      }),
    'POST /auth/step-up/passkey': async (request) => {
      answered = await request.json()
      return jsonResponse({ expires_at: '2026-01-01T00:10:00Z' })
    },
  })
  try {
    const view = render(dialog(() => (verified += 1)))
    const usePasskey = await view.findByRole('button', {
      name: 'Use a passkey',
    })
    // No authenticator app on this account: the field takes a recovery code.
    expect(view.getByLabelText('Recovery code')).toBeTruthy()

    fireEvent.click(usePasskey)
    await waitFor(() => expect(verified).toBe(1))
    expect(api.called('POST', '/auth/step-up/passkey/options')).toBe(true)
    expect(api.called('POST', '/auth/step-up')).toBe(false)
    expect(answered).toMatchObject({
      credential: { id: 'AQID', rawId: 'AQID', type: 'public-key' },
    })
  } finally {
    restore()
  }
})

test('a refused passkey says why and leaves the code field usable', async () => {
  const restore = installPasskeySupport(async () => {
    throw new DOMException('The operation was cancelled', 'NotAllowedError')
  })
  let verified = 0
  const api = mockApi({
    'GET /users/me/mfa': () => jsonResponse(PASSKEY_ONLY),
    'POST /auth/step-up/passkey/options': () =>
      jsonResponse({
        options: { publicKey: { challenge: 'AAEC', allowCredentials: [] } },
      }),
  })
  try {
    const view = render(dialog(() => (verified += 1)))
    fireEvent.click(await view.findByRole('button', { name: 'Use a passkey' }))
    await view.findByRole('alert')
    expect(verified).toBe(0)
    expect(api.called('POST', '/auth/step-up/passkey')).toBe(false)
    expect(
      (view.getByLabelText('Recovery code') as HTMLInputElement).disabled
    ).toBe(false)
  } finally {
    restore()
  }
})

test('a recovery code spent on verification is re-read by the account page', async () => {
  let reads = 0
  let verified = 0
  const api = mockApi({
    'GET /users/me/mfa': () => {
      reads += 1
      return jsonResponse({
        ...PASSKEY_ONLY,
        recovery_codes_remaining: reads === 1 ? 1 : 0,
      })
    },
    'POST /auth/step-up': () =>
      jsonResponse({ expires_at: '2026-01-01T00:10:00Z' }),
  })
  const view = render(dialog(() => (verified += 1)))
  const code = await view.findByLabelText('Recovery code')
  fireEvent.change(code, { target: { value: 'AAAAA-BBBBB' } })
  fireEvent.submit(code.closest('form')!)
  await waitFor(() => expect(verified).toBe(1))
  expect(api.called('POST', '/auth/step-up')).toBe(true)
  // The code is gone whatever the verified action does next.
  await waitFor(() => expect(reads).toBe(2))
})

test('an account with a passkey and no codes left is not asked for a code', async () => {
  const restore = installPasskeySupport(async () => null)
  mockApi({
    'GET /users/me/mfa': () =>
      jsonResponse({ ...PASSKEY_ONLY, recovery_codes_remaining: 0 }),
  })
  try {
    const view = render(dialog(() => {}))
    await view.findByRole('button', { name: 'Use a passkey' })
    expect(view.queryByLabelText('Recovery code')).toBeNull()
    expect(
      view.queryByRole('button', { name: 'Verify and continue' })
    ).toBeNull()
  } finally {
    restore()
  }
})

test('a read that started before the code was spent does not pass for the fresh one', async () => {
  let reads = 0
  let verified = 0
  let releaseFirstRead: () => void = () => {}
  const firstRead = new Promise<void>((resolve) => {
    releaseFirstRead = resolve
  })
  mockApi({
    'GET /users/me/mfa': async () => {
      reads += 1
      if (reads === 1) {
        // Answered from before the code was spent, and late.
        await firstRead
        return jsonResponse({ ...PASSKEY_ONLY, recovery_codes_remaining: 1 })
      }
      return jsonResponse({ ...PASSKEY_ONLY, recovery_codes_remaining: 0 })
    },
    'POST /auth/step-up': () =>
      jsonResponse({ expires_at: '2026-01-01T00:10:00Z' }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SensitiveActionVerificationDialog
          open
          mfaSetupRequired={false}
          onOpenChange={() => {}}
          onVerified={() => (verified += 1)}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  // Nothing is known yet, so the field takes any code.
  const code = await view.findByLabelText('TOTP or recovery code')
  fireEvent.change(code, { target: { value: 'AAAAA-BBBBB' } })
  fireEvent.submit(code.closest('form')!)
  await waitFor(() => expect(verified).toBe(1))
  releaseFirstRead()

  await waitFor(() => expect(reads).toBe(2))
  await waitFor(() =>
    expect(
      client.getQueryData<{ recovery_codes_remaining: number }>(
        getMfaStatusQueryKey()
      )?.recovery_codes_remaining
    ).toBe(0)
  )
})

/** Passkeys only, no codes left, and an instance that lost its address. */
const PASSKEYS_UNCONFIGURED = {
  ...PASSKEY_ONLY,
  recovery_codes_remaining: 0,
  passkeys: {
    configured: false,
    reason: 'This instance has no external URL configured.',
    setup_path: '/settings',
    rp_id: null,
    origin: null,
  },
}

test('a passkey account with no codes left is told what the instance is missing when passkeys are not configured', async () => {
  const restore = installPasskeySupport(async () => null)
  mockApi({
    'GET /users/me/mfa': () => jsonResponse(PASSKEYS_UNCONFIGURED),
  })
  try {
    const openChanges: boolean[] = []
    const view = render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <MemoryRouter>
          <SignedInAs role="admin">
            <SensitiveActionVerificationDialog
              open
              mfaSetupRequired={false}
              onOpenChange={(open) => openChanges.push(open)}
              onVerified={() => {}}
            />
          </SignedInAs>
        </MemoryRouter>
      </QueryClientProvider>
    )
    const alert = await view.findByRole('alert')
    expect(alert.textContent).toContain(
      'This instance has no external URL configured.'
    )
    expect(alert.textContent).not.toContain('configured address')
    expect(
      view.getByRole('link', { name: 'Set external URL' }).getAttribute('href')
    ).toBe('/settings')
    expect(view.queryByRole('button', { name: 'Use a passkey' })).toBeNull()

    // Following the link leaves the dialog: the page it opens would sit
    // behind it otherwise.
    fireEvent.click(view.getByRole('link', { name: 'Set external URL' }))
    expect(openChanges).toEqual([false])
  } finally {
    restore()
  }
})

test('someone who cannot open the settings is told whom to ask, not sent to a page that refuses them', async () => {
  const restore = installPasskeySupport(async () => null)
  mockApi({
    'GET /users/me/mfa': () => jsonResponse(PASSKEYS_UNCONFIGURED),
  })
  try {
    const view = render(<SignedInAs role="user">{dialog(() => {})}</SignedInAs>)
    const alert = await view.findByRole('alert')
    expect(alert.textContent).toContain(
      'Ask an administrator to set the external URL.'
    )
    expect(view.queryByRole('link', { name: 'Set external URL' })).toBeNull()
  } finally {
    restore()
  }
})
