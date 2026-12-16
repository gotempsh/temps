// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import { cleanup, render, waitFor } from '@testing-library/react'
import type { ApiKeyResponse } from '@/api/client'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import ApiKeyDetail from './ApiKeyDetail'

installBrowserWindow()
afterEach(() => cleanup())

function key(overrides: Partial<ApiKeyResponse>): ApiKeyResponse {
  return {
    id: 1,
    name: 'ci-runner-1',
    key_prefix: 'tk_example',
    role_type: 'reader',
    permissions: null,
    is_active: true,
    status: 'active',
    expiring_soon: true,
    expires_at: '2027-01-01T00:00:00Z',
    last_used_at: null,
    created_at: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}

function renderDetail() {
  return render(
    <QueryClientProvider client={createAppQueryClient()}>
      <MemoryRouter initialEntries={['/settings/keys/1']}>
        <Routes>
          <Route path="/settings/keys/:id" element={<ApiKeyDetail />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('the verdict turns Expired when the key expires while the page is open', async () => {
  // Expires a moment after the first read; the server then reports it expired.
  const expiresAt = new Date(Date.now() + 200).toISOString()
  let reads = 0
  const api = mockApi({
    'GET /api-keys/1': () => {
      reads += 1
      return jsonResponse(
        key(
          reads === 1
            ? { expires_at: expiresAt }
            : { expires_at: expiresAt, status: 'expired', expiring_soon: false }
        )
      )
    },
  })
  const view = renderDetail()
  expect(await view.findByText('Active')).toBeTruthy()

  await waitFor(() => expect(view.getByText('Expired')).toBeTruthy(), {
    timeout: 5000,
  })
  expect(reads).toBe(2)
  api.restore()
})

test('a key from a server that sends no status still opens', async () => {
  const api = mockApi({
    'GET /api-keys/1': () =>
      jsonResponse({ ...key({}), status: undefined, expiring_soon: undefined }),
  })
  const view = renderDetail()
  expect(await view.findByText('ci-runner-1')).toBeTruthy()
  expect(view.getByText('Unknown')).toBeTruthy()
  expect(view.getByRole('button', { name: /deactivate/i })).toBeTruthy()
  api.restore()
})
