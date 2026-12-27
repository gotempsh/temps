// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { getEncryptionKeyOptions } from '@/api/client/@tanstack/react-query.gen'
import type { EncryptionKeyState } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { EncryptionKeyBanner } from './EncryptionKeyBanner'

afterEach(cleanup)

function banner(state: EncryptionKeyState, role = 'admin') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getEncryptionKeyOptions().queryKey, {
    state,
    source: '/data/encryption_key',
    since: '2026-01-15T12:30:00Z',
    secrets_opened: 0,
    secrets_tried: 4,
    unopened: ['webhooks.secret'],
  })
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

test('is not there while the key fits or nothing shows that it does not', () => {
  for (const state of ['confirmed', 'not_confirmed'] as const) {
    expect(banner(state).container.textContent).toBe('')
    cleanup()
  }
})

test('an answer cached for an administrator is not shown to anybody else', () => {
  expect(banner('does_not_fit', 'user').container.textContent).toBe('')
})
