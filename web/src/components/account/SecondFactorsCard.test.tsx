// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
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
  passkeys: PasskeyListResponse = { passkeys: [], max_passkeys: 10 }
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getMfaStatusQueryKey(), status)
  client.setQueryData(listPasskeysQueryKey(), passkeys)
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SecondFactorsCard onEnabledChange={() => undefined} />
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
})
