// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import type { ConnectionResponse, UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ConnectionScopeControl } from './ConnectionScopeControl'

installBrowserWindow()
afterEach(cleanup)

const OWNER_ID = 4

const TOKEN_CONNECTION: ConnectionResponse = {
  id: 9,
  provider_id: 3,
  user_id: OWNER_ID,
  owner_name: 'Ana',
  account_name: 'example-org',
  account_type: 'User',
  scope: 'personal',
  access: { read: true, write: true },
  consecutive_health_failures: 0,
  has_authenticated_credentials: true,
  health_status: 'healthy',
  is_active: true,
  is_expired: false,
  synced_repository_count: 0,
  syncing: false,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

function renderAs(
  viewer: { id: number; role: string },
  connection: ConnectionResponse
) {
  const user = { ...viewer, name: 'Viewer' } as unknown as UserResponse
  let changed = 0
  render(
    <QueryClientProvider client={new QueryClient()}>
      <AuthContext.Provider
        value={{
          user,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <ConnectionScopeControl
          connection={connection}
          onChanged={() => {
            changed += 1
          }}
        />
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  return { changes: () => changed }
}

test('sharing a token warns first and only then changes the scope', async () => {
  const bodies: unknown[] = []
  const api = mockApi({
    'PATCH /git-connections/9': async (request: Request) => {
      bodies.push(await request.json())
      return jsonResponse({ ...TOKEN_CONNECTION, scope: 'team' })
    },
  })
  try {
    const view = renderAs({ id: OWNER_ID, role: 'user' }, TOKEN_CONNECTION)
    fireEvent.click(screen.getByRole('button', { name: 'Share' }))
    await screen.findByText(/push commits with Ana's token/)
    expect(api.called('PATCH', '/git-connections/9')).toBe(false)

    fireEvent.click(screen.getByRole('button', { name: 'Share token' }))
    await waitFor(() => expect(view.changes()).toBe(1))
    expect(bodies).toEqual([{ scope: 'team' }])
  } finally {
    api.restore()
  }
})

test('sharing an app installation needs no warning', async () => {
  const api = mockApi({
    'PATCH /git-connections/9': () =>
      jsonResponse({ ...TOKEN_CONNECTION, scope: 'team' }),
  })
  try {
    const view = renderAs(
      { id: OWNER_ID, role: 'user' },
      { ...TOKEN_CONNECTION, installation_id: '4242' }
    )
    fireEvent.click(screen.getByRole('button', { name: 'Share' }))
    await waitFor(() => expect(view.changes()).toBe(1))
  } finally {
    api.restore()
  }
})

test('an administrator takes a shared connection back but cannot share one', () => {
  const admin = { id: 1, role: 'admin' }
  renderAs(admin, { ...TOKEN_CONNECTION, scope: 'team', shared_by: 'Ana' })
  screen.getByText('shared by Ana')
  screen.getByRole('button', { name: 'Make personal' })
  cleanup()

  renderAs(admin, TOKEN_CONNECTION)
  screen.getByText('Only its owner')
  expect(screen.queryByRole('button')).toBeNull()
})

test('a teammate sees who shared it and is offered no change', () => {
  renderAs(
    { id: 7, role: 'user' },
    { ...TOKEN_CONNECTION, scope: 'team', shared_by: 'Ana' }
  )
  screen.getByText('Everyone')
  expect(screen.queryByRole('button')).toBeNull()
})

test('an owner who can only read, and an app nobody owns, offer no change', () => {
  renderAs({ id: OWNER_ID, role: 'reader' }, TOKEN_CONNECTION)
  screen.getByText('Only its owner')
  expect(screen.queryByRole('button')).toBeNull()
  cleanup()

  renderAs(
    { id: 1, role: 'admin' },
    { ...TOKEN_CONNECTION, user_id: 0, owner_name: null, scope: 'team' }
  )
  screen.getByText('Everyone')
  expect(screen.queryByRole('button')).toBeNull()
})
