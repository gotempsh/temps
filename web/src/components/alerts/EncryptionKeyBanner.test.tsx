// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { getEncryptionKeyOptions } from '@/api/client/@tanstack/react-query.gen'
import { client as sdk } from '@/api/client/client.gen'
import type { EncryptionKeyState } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { EncryptionKeyBanner } from './EncryptionKeyBanner'

afterEach(cleanup)

const answer = (state: EncryptionKeyState, tried = 4) => ({
  state,
  source: '/data/encryption_key',
  since: '2026-01-15T12:30:00Z',
  secrets_opened: 0,
  secrets_tried: tried,
  unopened: ['webhooks.secret'],
})

function banner(state: EncryptionKeyState, role = 'admin', tried = 4) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getEncryptionKeyOptions().queryKey, answer(state, tried))
  return show(client, role)
}

function show(client: QueryClient, role: string) {
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role } } as never}>
        <EncryptionKeyBanner />
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('says that the key does not fit and which file belongs there', () => {
  const text = banner('does_not_fit').getByRole('alert').textContent
  expect(text).toContain('it opened 0 of 4')
  expect(text).toContain('Put the original key back at /data/encryption_key')
})

test('does not say that new secrets are enough while another key is on record', () => {
  const text = banner('does_not_fit', 'admin', 0).getByRole('alert').textContent
  expect(text).toContain('Put the original key back at /data/encryption_key')
  expect(text).not.toContain('enter the secrets again')
  cleanup()
  expect(banner('does_not_fit').getByRole('alert').textContent).toContain(
    'enter the secrets again'
  )
})

test('is not there while the key fits or nothing shows that it does not', () => {
  for (const state of ['confirmed', 'not_confirmed'] as const) {
    expect(banner(state).container.textContent).toBe('')
    cleanup()
  }
})

test('is there after a first request that failed', async () => {
  let requests = 0
  const before = sdk.getConfig()
  sdk.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async () => {
        requests += 1
        return requests === 1
          ? Response.json({ title: 'Unavailable' }, { status: 503 })
          : Response.json(answer('does_not_fit'))
      },
      { preconnect: fetch.preconnect }
    ),
  })
  try {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: 1, retryDelay: 0 } },
    })
    const alert = await show(client, 'admin').findByRole('alert')
    expect(alert.textContent).toContain('it opened 0 of 4')
    expect(requests).toBe(2)
  } finally {
    sdk.setConfig({ baseUrl: before.baseUrl, fetch: before.fetch })
  }
})

test('an answer cached for an administrator is not shown to anybody else', () => {
  expect(banner('does_not_fit', 'user').container.textContent).toBe('')
})
