// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { EnvironmentPostgresLoginCard } from './EnvironmentPostgresLoginCard'

installBrowserWindow()
afterEach(cleanup)

const PATH = '/projects/9/environments/20/postgres-login'
const LABEL = 'Use its own login'

function renderCard(role: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: {
            id: 1,
            name: 'Example User',
            username: 'example',
            avatar_url: '',
            mfa_enabled: false,
            role,
          },
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <EnvironmentPostgresLoginCard projectId={9} environmentId={20} />
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

const follows = {
  enabled: false,
  login: 'project',
  handing_over_service_ids: [],
}

test('checks this environment first and saves only on request', async () => {
  const changes: unknown[] = []
  const api = mockApi({
    [`GET ${PATH}`]: () => jsonResponse(follows),
    [`GET ${PATH}/preview`]: () =>
      jsonResponse({
        databases: [
          {
            service_id: 4,
            service_name: 'main-db',
            database: 'shop_production',
            environment: 'production',
            outcome: 'ready',
            reasons: [],
            objects: 3,
            administrator_extensions: [],
          },
        ],
        truncated: false,
      }),
    [`PUT ${PATH}`]: async (request) => {
      changes.push(await request.json())
      return jsonResponse({
        enabled: true,
        login: 'environment',
        handing_over_service_ids: [4],
      })
    },
  })
  const screen = renderCard('admin')
  expect(
    await screen.findByText(
      'The next deployment can open the databases of every environment.'
    )
  ).toBeTruthy()
  fireEvent.click(screen.getByRole('switch', { name: LABEL }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Check databases' })
  )
  expect(await screen.findByText('3 objects change owner')).toBeTruthy()
  expect(api.called('PUT', PATH)).toBe(false)
  // Turned off and on again, the answer is still there.
  fireEvent.click(screen.getByRole('switch', { name: LABEL }))
  await waitFor(() =>
    expect(screen.queryByText('3 objects change owner')).toBeNull()
  )
  fireEvent.click(screen.getByRole('switch', { name: LABEL }))
  expect(await screen.findByText('3 objects change owner')).toBeTruthy()

  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(changes).toEqual([{ enabled: true }]))
  expect(
    await screen.findByText(
      'The next deployment can open only this environment’s databases.'
    )
  ).toBeTruthy()
  expect(screen.getByText(/previous login keeps access/)).toBeTruthy()
})

test('shows why a shared database refuses the switch', async () => {
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse(follows),
    [`PUT ${PATH}`]: () =>
      jsonResponse({ detail: 'Database shop is shared' }, 409),
  })
  const screen = renderCard('admin')
  fireEvent.click(await screen.findByRole('switch', { name: LABEL }))
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect(await screen.findByText('Database shop is shared')).toBeTruthy()
})

test('others see the setting without being able to change it', async () => {
  mockApi({ [`GET ${PATH}`]: () => jsonResponse(follows) })
  const screen = renderCard('user')
  const toggle = await screen.findByRole('switch', { name: LABEL })
  expect(toggle.hasAttribute('disabled')).toBe(true)
  expect(
    screen.getByText('An instance administrator can change this setting.')
  ).toBeTruthy()
})
