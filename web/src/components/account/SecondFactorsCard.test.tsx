// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type {
  PasskeyListResponse,
  SecondFactorStatusResponse,
} from '@/api/client'
import {
  getMfaStatusQueryKey,
  listOwnSessionsQueryKey,
  listPasskeysQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { installPasskeySupport } from '@/test/passkey-support'
import { SignedInAs } from '@/test/signed-in-as'

import { SecondFactorsCard } from './SecondFactorsCard'

installBrowserWindow()
afterEach(cleanup)

const NO_FACTORS: SecondFactorStatusResponse = {
  mfa_enabled: false,
  totp_enabled: false,
  passkey_count: 0,
  max_passkeys: 10,
  recovery_codes_remaining: 0,
  has_password: true,
  passkeys: {
    configured: false,
    reason: 'This instance has no external URL configured.',
    setup_path: '/settings',
    rp_id: null,
    origin: null,
  },
}

function renderCard(
  status: SecondFactorStatusResponse,
  passkeys: PasskeyListResponse = { passkeys: [], max_passkeys: 10 },
  role = 'admin'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getMfaStatusQueryKey(), status)
  client.setQueryData(listPasskeysQueryKey(), passkeys)
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SignedInAs role={role}>
          <SecondFactorsCard onEnabledChange={() => undefined} />
        </SignedInAs>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

/**
 * Whether the button labelled `label` carries the `disabled` attribute. The
 * class list is dropped first: it always mentions `disabled:` variants.
 */
function isDisabled(markup: string, label: string): boolean {
  const end = markup.indexOf(`${label}</button>`)
  expect(end).toBeGreaterThan(-1)
  const tag = markup.slice(markup.lastIndexOf('<button', end), end)
  return /\sdisabled(=|\s|>|$)/.test(tag.replace(/class="[^"]*"/, ''))
}

describe('SecondFactorsCard', () => {
  test('keeps passkeys visible when the instance cannot offer them, says why and links to the fix', () => {
    const markup = renderCard(NO_FACTORS)

    expect(markup).toContain('Passkeys')
    expect(markup).toContain('This instance has no external URL configured.')
    expect(markup).toContain('href="/settings"')
    expect(isDisabled(markup, 'Add passkey')).toBe(true)
    // The other factor is unaffected by the missing address.
    expect(isDisabled(markup, 'Set up')).toBe(false)
    // Nothing to turn off yet.
    expect(markup).not.toContain('Turn off two-factor authentication')
    // Labels stay within three words; titles carry no paragraph of their own.
    expect(markup).toContain('Set external URL</a>')
    expect(markup).not.toContain('Ask for a second proof')
  })

  test('tells someone who cannot open the settings whom to ask instead of linking there', () => {
    const markup = renderCard(NO_FACTORS, undefined, 'user')

    expect(markup).toContain('This instance has no external URL configured.')
    expect(markup).toContain('Ask an administrator to set the external URL.')
    expect(markup).not.toContain('href="/settings"')
  })

  test('points at the configured address when the page is open on another host', () => {
    const markup = renderCard({
      ...NO_FACTORS,
      passkeys: {
        configured: true,
        reason: null,
        setup_path: null,
        rp_id: 'console.example.test',
        origin: 'https://console.example.test',
      },
    })

    expect(markup).toContain('console.example.test')
    expect(markup).toContain('href="https://console.example.test/account"')
    // A long address in the label could not wrap on a phone.
    expect(markup).toContain('Open configured address</a>')
    expect(isDisabled(markup, 'Add passkey')).toBe(true)
  })

  test('lists the passkeys of an enrolled account with labelled row actions', () => {
    const markup = renderCard(
      {
        ...NO_FACTORS,
        mfa_enabled: true,
        totp_enabled: true,
        passkey_count: 1,
        recovery_codes_remaining: 8,
      },
      {
        max_passkeys: 10,
        passkeys: [
          {
            id: 7,
            name: 'Work laptop',
            created_at: '2026-01-05T10:00:00Z',
            last_used_at: null,
          },
        ],
      }
    )

    expect(markup).toContain('Work laptop')
    expect(markup).toContain('aria-label="Rename passkey Work laptop"')
    expect(markup).toContain('aria-label="Remove passkey Work laptop"')
    expect(markup).toContain('1 of 10')
    expect(markup).toContain('8 unused codes left')
    expect(markup).toContain('Turn off two-factor authentication')
    // An authenticator app that is set up is removed, not set up again.
    expect(markup).not.toContain('Set up</button>')
  })

  test('a first passkey keeps its recovery codes on screen when the refresh after it fails, and re-reads the sessions it ended', async () => {
    const bytes = (...values: number[]) => new Uint8Array(values).buffer
    const restore = installPasskeySupport(
      async () => null,
      async () => ({
        id: 'AQID',
        rawId: bytes(1, 2, 3),
        type: 'public-key',
        response: {
          attestationObject: bytes(4),
          clientDataJSON: bytes(5),
        },
      })
    )
    const hostname = window.location.hostname
    const ready: SecondFactorStatusResponse = {
      ...NO_FACTORS,
      has_password: false,
      passkeys: {
        configured: true,
        reason: null,
        setup_path: null,
        rp_id: hostname,
        origin: window.location.origin,
      },
    }
    let statusReads = 0
    mockApi({
      'GET /users/me/mfa': () => {
        statusReads += 1
        return statusReads === 1
          ? jsonResponse(ready)
          : jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
      },
      'GET /users/me/mfa/passkeys': () =>
        jsonResponse({ passkeys: [], max_passkeys: 10 }),
      'POST /users/me/mfa/passkeys/options': () =>
        jsonResponse({
          options: {
            publicKey: {
              challenge: 'AAEC',
              user: { id: 'AQ', name: 'pat', displayName: 'Pat' },
              excludeCredentials: [],
            },
          },
        }),
      'POST /users/me/mfa/passkeys': () =>
        jsonResponse(
          {
            passkey: {
              id: 1,
              name: 'Laptop',
              created_at: '2026-01-05T10:00:00Z',
              last_used_at: null,
            },
            recovery_codes: ['AAAAA-BBBBB'],
          },
          201
        ),
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    // The session list another card on the page holds.
    client.setQueryData(listOwnSessionsQueryKey(), { sessions: [] })
    let enabledChanges = 0
    try {
      const view = render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <SecondFactorsCard onEnabledChange={() => (enabledChanges += 1)} />
          </MemoryRouter>
        </QueryClientProvider>
      )
      fireEvent.click(await view.findByRole('button', { name: 'Add passkey' }))
      const name = await view.findByLabelText('Name')
      fireEvent.change(name, { target: { value: 'Laptop' } })
      fireEvent.submit(name.closest('form')!)

      await view.findByText('AAAAA-BBBBB')
      await waitFor(() =>
        expect(client.getQueryState(getMfaStatusQueryKey())?.status).toBe(
          'error'
        )
      )
      // These codes cannot be read again: a failed refresh must not take
      // them off the screen, while the card says its state is unknown.
      await view.findByText('Your second factors could not be loaded.')
      expect(view.getByText('AAAAA-BBBBB')).toBeTruthy()
      expect(enabledChanges).toBe(1)
      expect(
        client.getQueryState(listOwnSessionsQueryKey())?.isInvalidated
      ).toBe(true)
    } finally {
      restore()
    }
  })

  test('turning two-factor authentication off does not keep showing it as on when the read after it fails', async () => {
    const enrolled: SecondFactorStatusResponse = {
      ...NO_FACTORS,
      mfa_enabled: true,
      totp_enabled: true,
      recovery_codes_remaining: 8,
    }
    let turnedOff = false
    let failReads = true
    mockApi({
      'GET /users/me/mfa': () => {
        if (!turnedOff) return jsonResponse(enrolled)
        return failReads
          ? jsonResponse({ title: 'Internal Server Error', status: 500 }, 500)
          : jsonResponse(NO_FACTORS)
      },
      'GET /users/me/mfa/passkeys': () =>
        jsonResponse({ passkeys: [], max_passkeys: 10 }),
      'DELETE /users/me/mfa': () => {
        turnedOff = true
        return new Response(null, { status: 204 })
      },
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    let enabledChanges = 0
    const view = render(
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <SecondFactorsCard onEnabledChange={() => (enabledChanges += 1)} />
        </MemoryRouter>
      </QueryClientProvider>
    )
    await view.findByText(/8 unused codes left/)
    fireEvent.click(
      view.getByRole('button', { name: 'Turn off two-factor authentication' })
    )
    fireEvent.click(await view.findByRole('button', { name: 'Turn off' }))

    // What was loaded before the change is no longer true, and the read
    // that would replace it failed: the card says so and offers it again.
    await view.findByText('Your second factors could not be loaded.')
    expect(view.queryByText(/8 unused codes left/)).toBeNull()
    expect(
      view.queryByRole('button', { name: 'Turn off two-factor authentication' })
    ).toBeNull()
    expect(enabledChanges).toBe(1)

    failReads = false
    fireEvent.click(view.getByRole('button', { name: 'Try again' }))
    await view.findByRole('button', { name: 'Set up' })
    expect(
      view.queryByText('Your second factors could not be loaded.')
    ).toBeNull()
  })

  test('confirming an authenticator app asks to verify again when the verification ran out, then confirms', async () => {
    const passkeyAccount: SecondFactorStatusResponse = {
      ...NO_FACTORS,
      mfa_enabled: true,
      passkey_count: 1,
      recovery_codes_remaining: 8,
    }
    let confirmations = 0
    const api = mockApi({
      'GET /users/me/mfa': () => jsonResponse(passkeyAccount),
      'GET /users/me/mfa/passkeys': () =>
        jsonResponse({
          passkeys: [
            {
              id: 1,
              name: 'Laptop',
              created_at: '2026-01-05T10:00:00Z',
              last_used_at: null,
            },
          ],
          max_passkeys: 10,
        }),
      'POST /users/me/mfa/setup': () =>
        jsonResponse({
          secret_key: 'JBSWY3DPEHPK3PXP',
          qr_code: '',
          recovery_codes: [],
        }),
      'POST /users/me/mfa/verify': () => {
        confirmations += 1
        return confirmations === 1
          ? jsonResponse(
              {
                title: 'Verification required',
                status: 428,
                error_code: 'STEP_UP_REQUIRED',
                mfa_setup_required: false,
              },
              428
            )
          : new Response(null, { status: 204 })
      },
      'POST /auth/step-up': () =>
        jsonResponse({ expires_at: '2026-01-01T00:10:00Z' }),
    })
    const view = render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <MemoryRouter>
          <SecondFactorsCard onEnabledChange={() => undefined} />
        </MemoryRouter>
      </QueryClientProvider>
    )
    fireEvent.click(await view.findByRole('button', { name: 'Set up' }))
    const code = await view.findByLabelText('Verification code')
    fireEvent.change(code, { target: { value: '123456' } })
    fireEvent.submit(code.closest('form')!)

    // The server wants a factor the account already has, not an error toast.
    await view.findByText('Verify this sensitive action')
    const recoveryCode = await view.findByLabelText('Recovery code')
    fireEvent.change(recoveryCode, { target: { value: 'AAAAA-BBBBB' } })
    fireEvent.submit(recoveryCode.closest('form')!)

    await waitFor(() => expect(confirmations).toBe(2))
    expect(api.called('POST', '/auth/step-up')).toBe(true)
  })

  test('a failed refresh keeps the verification prompt and what was typed in it', async () => {
    let failing = false
    let reads = 0
    mockApi({
      'GET /users/me/mfa': () => {
        reads += 1
        return failing
          ? jsonResponse({ title: 'Internal server error', status: 500 }, 500)
          : jsonResponse({
              ...NO_FACTORS,
              mfa_enabled: true,
              totp_enabled: true,
              recovery_codes_remaining: 8,
            })
      },
      'GET /users/me/mfa/passkeys': () =>
        jsonResponse({ passkeys: [], max_passkeys: 10 }),
      'DELETE /users/me/mfa': () =>
        jsonResponse(
          {
            title: 'Verification required',
            status: 428,
            error_code: 'STEP_UP_REQUIRED',
            mfa_setup_required: false,
          },
          428
        ),
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = render(
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <SecondFactorsCard onEnabledChange={() => undefined} />
        </MemoryRouter>
      </QueryClientProvider>
    )
    fireEvent.click(
      await view.findByRole('button', {
        name: 'Turn off two-factor authentication',
      })
    )
    const confirm = await view.findByRole('alertdialog')
    fireEvent.click(within(confirm).getByRole('button', { name: /^Turn off/ }))
    const code = await view.findByLabelText('TOTP or recovery code')
    fireEvent.change(code, { target: { value: '123456' } })

    failing = true
    const before = reads
    await client.refetchQueries({ queryKey: getMfaStatusQueryKey() })
    expect(reads).toBeGreaterThan(before)
    await view.findByText('Your second factors could not be loaded.')

    // The same field, not a new empty one: a rebuilt prompt would also forget
    // a verification that is under way and let it be cancelled.
    expect(view.getByLabelText('TOTP or recovery code')).toBe(code)
    expect((code as HTMLInputElement).value).toBe('123456')
  })
})
