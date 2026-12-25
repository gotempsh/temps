// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  QueryClient,
  QueryClientProvider,
  useQuery,
} from '@tanstack/react-query'
import { listSsoRoleElevationsOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import type { UserAccessActionTarget } from './user-access-action'
import { UserAccessActionDialog } from './UserAccessActionDialog'

installBrowserWindow()
afterEach(cleanup)

/** Stands in for the role requests listed on the same page. */
function RoleRequests() {
  useQuery(listSsoRoleElevationsOptions({ query: { page: 1, page_size: 10 } }))
  return null
}

function dialog(
  action: UserAccessActionTarget['action'] = 'reset_sso_link',
  onClose: () => void = () => {}
) {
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
          action,
        }}
        onClose={onClose}
      />
      <RoleRequests />
    </QueryClientProvider>
  )
}

const directory = { id: 2, name: 'Company directory' }
const roleRequests = () =>
  jsonResponse({ items: [], total: 0, page: 1, page_size: 10 })

test('a reset is sent for the provider it is about', async () => {
  const api = mockApi({
    'GET /users/sso-role-elevations': roleRequests,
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

test('a reset that waits for a second person closes the dialog', async () => {
  mockApi({
    'GET /users/sso-role-elevations': roleRequests,
    'GET /admin/oidc/providers': () => jsonResponse([directory]),
    'DELETE /users/4/sso-link/2': () =>
      jsonResponse(
        {
          title: 'Approval Required',
          error_code: 'APPROVAL_REQUIRED',
          approval_request_id: 41,
        },
        403
      ),
  })
  let closed = 0
  const view = dialog('reset_sso_link', () => {
    closed += 1
  })
  const reset = await view.findByRole('button', { name: 'Reset' })
  await waitFor(() => expect(reset.hasAttribute('disabled')).toBe(false))
  await act(async () => {
    fireEvent.click(reset)
  })
  await waitFor(() => expect(closed).toBe(1))
})

test('with several providers one has to be chosen first', async () => {
  const api = mockApi({
    'GET /users/sso-role-elevations': roleRequests,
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

for (const [action, verb, method, path] of [
  ['reset_sso_link', 'Reset', 'DELETE', '/users/4/sso-link/2'],
  ['revoke_sessions', 'Sign out', 'DELETE', '/users/4/sessions'],
] as const) {
  test(`${action} reloads the role requests it may have withdrawn`, async () => {
    const api = mockApi({
      'GET /users/sso-role-elevations': roleRequests,
      'GET /admin/oidc/providers': () => jsonResponse([directory]),
      [`${method} ${path}`]: () =>
        jsonResponse({ sessions_revoked: 1, role_request_withdrawn: true }),
    })
    const loads = () =>
      api.calls.filter((call) => call.path === '/users/sso-role-elevations')
        .length
    const view = dialog(action)
    await waitFor(() => expect(loads()).toBe(1))
    const run = await view.findByRole('button', { name: verb })
    await waitFor(() => expect(run.hasAttribute('disabled')).toBe(false))
    await act(async () => {
      fireEvent.click(run)
    })
    await waitFor(() => expect(loads()).toBe(2))
  })
}
