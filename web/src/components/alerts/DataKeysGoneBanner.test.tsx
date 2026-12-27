// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { getEncryptionStatusOptions } from '@/api/client/@tanstack/react-query.gen'
import type { EncryptionStatusResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { DataKeysGoneBanner } from './DataKeysGoneBanner'

afterEach(cleanup)

function banner(state: EncryptionStatusResponse['state'], role = 'admin') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getEncryptionStatusOptions().queryKey, {
    key_provider: 'local',
    key_ref: 'local:0a1b2c3d',
    state,
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role } } as never}>
        <DataKeysGoneBanner />
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('says that secrets are not saved, and what ends it', () => {
  const text = banner('keys_gone').getByRole('alert').textContent
  expect(text).toContain('Secrets cannot be saved')
  expect(text).toContain('restart Temps')
})

test('warns against a restart while the server is the last to have a key', () => {
  const text = banner('keys_damaged').getByRole('alert').textContent
  expect(text).toContain('Secrets cannot be saved')
  expect(text).toContain('Do not restart Temps')
})

test('says nothing while the keys are there, or to somebody else', () => {
  expect(banner('data_keys').container.textContent).toBe('')
  cleanup()
  expect(banner('keys_gone', 'user').container.textContent).toBe('')
})
