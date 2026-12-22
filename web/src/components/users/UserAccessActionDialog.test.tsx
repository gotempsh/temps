// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { UserAccessActionDialog } from './UserAccessActionDialog'

installBrowserWindow()
afterEach(cleanup)

function dialog() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <UserAccessActionDialog
        target={{
          id: 4,
          name: 'Pat',
          email: 'pat@example.test',
          action: 'reset_sso_link',
        }}
        onClose={() => {}}
      />
    </QueryClientProvider>
  )
}

const directory = { id: 2, name: 'Company directory' }

test('a reset is sent for the provider it is about', async () => {
  const api = mockApi({
    'GET /admin/oidc/providers': () => jsonResponse([directory]),
    'DELETE /users/4/sso-link/2': () =>
      jsonResponse({
        identities_removed: 1,
        sessions_revoked: 1,
        role_request_withdrawn: false,
        link_allowed_until: '2026-01-15T11:30:00Z',
      }),
  })
  const view = dialog()
  const reset = await view.findByRole('button', { name: 'Reset' })
  await waitFor(() => expect(reset.hasAttribute('disabled')).toBe(false))
  await act(async () => {
    fireEvent.click(reset)
  })
  await waitFor(() =>
    expect(api.called('DELETE', '/users/4/sso-link/2')).toBe(true)
  )
})

test('with several providers one has to be chosen first', async () => {
  const api = mockApi({
    'GET /admin/oidc/providers': () =>
      jsonResponse([directory, { id: 3, name: 'Contractor directory' }]),
  })
  const view = dialog()
  await view.findByText('Choose a provider')
  const reset = view.getByRole('button', { name: 'Reset' })
  expect(reset.hasAttribute('disabled')).toBe(true)
  fireEvent.click(reset)
  expect(api.calls.some((call) => call.method === 'DELETE')).toBe(false)
})
