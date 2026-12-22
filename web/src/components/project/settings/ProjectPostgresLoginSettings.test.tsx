// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { clearFormDraft } from '@/lib/form-draft'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { ProjectPostgresLoginSettings } from './ProjectPostgresLoginSettings'

installBrowserWindow()
afterEach(() => {
  cleanup()
  clearFormDraft('projects:9:postgres-login')
})

const PATH = '/projects/9/postgres-login'
const LABEL = 'Use a project login'

function renderSettings(role: string) {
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
        <ProjectPostgresLoginSettings projectId={9} />
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('saves each switch direction and explains when new credentials apply', async () => {
  const changes: boolean[] = []
  let enabled = false
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse({ enabled }),
    [`PUT ${PATH}`]: async (request) => {
      const requested = (await request.json()) as { enabled: boolean }
      enabled = requested.enabled
      changes.push(enabled)
      return jsonResponse({ enabled })
    },
  })
  const screen = renderSettings('admin')
  const toggle = await screen.findByRole('switch', { name: LABEL })
  const save = screen.getByRole('button', { name: 'Save' })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  expect(save.hasAttribute('disabled')).toBe(true)
  fireEvent.click(toggle)
  await waitFor(() => expect(toggle.getAttribute('aria-checked')).toBe('true'))
  expect(changes).toEqual([])
  fireEvent.click(save)
  await waitFor(() => expect(changes).toEqual([true]))
  expect(
    screen.getByText(/Open connections keep their current login/)
  ).toBeTruthy()
  await waitFor(() => expect(toggle.getAttribute('aria-busy')).toBe('false'))
  fireEvent.click(toggle)
  await waitFor(() => expect(toggle.getAttribute('aria-checked')).toBe('false'))
  expect(changes).toEqual([true])
  fireEvent.click(save)
  await waitFor(() => expect(changes).toEqual([true, false]))
})

test('shows the mode without sending writes for non-administrators', async () => {
  const api = mockApi({
    [`GET ${PATH}`]: () => jsonResponse({ enabled: true }),
  })
  const screen = renderSettings('user')
  const toggle = await screen.findByRole('switch', { name: LABEL })
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(toggle.getAttribute('aria-disabled')).toBe('true')
  expect(
    screen.getByRole('button', { name: 'Save' }).hasAttribute('disabled')
  ).toBe(true)
  fireEvent.click(toggle)
  expect(api.called('PUT', PATH)).toBe(false)
})

test('preserves an unsaved choice across navigation and shows save errors inline', async () => {
  const api = mockApi({
    [`GET ${PATH}`]: () => jsonResponse({ enabled: false }),
    [`PUT ${PATH}`]: () => jsonResponse({ detail: 'The service is busy' }, 409),
  })
  const first = renderSettings('admin')
  fireEvent.click(await first.findByRole('switch', { name: LABEL }))
  first.unmount()

  const second = renderSettings('admin')
  const toggle = await second.findByRole('switch', { name: LABEL })
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect(api.called('PUT', PATH)).toBe(false)
  const save = second.getByRole('button', { name: 'Save' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false))
  fireEvent.click(save)
  expect(await second.findByText('The service is busy')).toBeTruthy()
  expect(toggle.getAttribute('aria-checked')).toBe('true')
})

test('checks the databases only when asked and shows what blocks the switch', async () => {
  const database = {
    service_id: 4,
    service_name: 'main-db',
    environment: 'production',
    reasons: [],
    objects: 0,
    administrator_extensions: [],
  }
  const api = mockApi({
    [`GET ${PATH}`]: () => jsonResponse({ enabled: false }),
    [`GET ${PATH}/preview`]: () =>
      jsonResponse({
        databases: [
          { ...database, database: 'shop', outcome: 'ready', objects: 7 },
          {
            ...database,
            database: 'shared',
            outcome: 'blocked',
            reasons: ['The database is also linked to another project'],
          },
        ],
        truncated: false,
      }),
  })
  const screen = renderSettings('admin')
  const toggle = await screen.findByRole('switch', { name: LABEL })
  expect(screen.queryByRole('button', { name: 'Check databases' })).toBeNull()
  fireEvent.click(toggle)
  const check = await screen.findByRole('button', { name: 'Check databases' })
  expect(api.called('GET', `${PATH}/preview`)).toBe(false)
  fireEvent.click(check)
  expect(await screen.findByText('7 objects change owner')).toBeTruthy()
  expect(screen.getByText('Blocked')).toBeTruthy()
  expect(
    screen.getByText('The database is also linked to another project')
  ).toBeTruthy()
  expect(api.called('PUT', PATH)).toBe(false)
})

test('every check asks the server again, also after the switch was off', async () => {
  let checks = 0
  mockApi({
    [`GET ${PATH}`]: () => jsonResponse({ enabled: false }),
    [`GET ${PATH}/preview`]: () => {
      checks += 1
      return jsonResponse({
        databases: [
          {
            service_id: 4,
            service_name: 'main-db',
            environment: null,
            database: `answer-${checks}`,
            outcome: 'new',
            reasons: [],
            objects: 0,
            administrator_extensions: [],
          },
        ],
        truncated: false,
      })
    },
  })
  const screen = renderSettings('admin')
  const toggle = await screen.findByRole('switch', { name: LABEL })
  const check = async () =>
    fireEvent.click(
      await screen.findByRole('button', { name: 'Check databases' })
    )

  fireEvent.click(toggle)
  await check()
  expect(await screen.findByText('answer-1')).toBeTruthy()
  await check()
  expect(await screen.findByText('answer-2')).toBeTruthy()

  fireEvent.click(toggle)
  await waitFor(() => expect(screen.queryByText('answer-2')).toBeNull())
  fireEvent.click(toggle)
  await check()
  expect(await screen.findByText('answer-3')).toBeTruthy()
  expect(checks).toBe(3)
})
