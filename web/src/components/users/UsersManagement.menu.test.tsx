// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { UsersManagement } from './UsersManagement'

installBrowserWindow()
afterEach(cleanup)

const listedUser = {
  user: {
    id: 9,
    name: 'Listed Person',
    username: 'listed',
    email: 'listed@example.test',
    image: '',
    email_verified: true,
    mfa_enabled: false,
    must_change_password: false,
    created_at: 0,
    updated_at: 0,
  },
  roles: [],
}

const client = new QueryClient()

function page(role: string, listed: typeof listedUser = listedUser) {
  const user: UserResponse = {
    id: 3,
    name: 'Example User',
    username: 'example',
    avatar_url: '',
    mfa_enabled: false,
    role,
  }
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AuthContext.Provider
          value={{
            user,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <UsersManagement
            users={[listed] as never}
            isLoading={false}
            error={undefined}
            reloadUsers={() => {}}
            onEditUser={() => {}}
          />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('an administrator can open the row menu', async () => {
  const view = render(page('admin'))
  await act(async () => {
    fireEvent.pointerDown(view.getByRole('button', { name: 'Open menu' }), {
      button: 0,
      ctrlKey: false,
    })
  })
  expect(await view.findByText('Manage roles')).toBeTruthy()
})

test('a row menu left open when access is revoked stays closed when it is restored', async () => {
  const view = render(page('admin'))
  await act(async () => {
    fireEvent.pointerDown(view.getByRole('button', { name: 'Open menu' }), {
      button: 0,
      ctrlKey: false,
    })
  })
  expect(await view.findByText('Manage roles')).toBeTruthy()

  await act(async () => {
    view.rerender(page('user'))
  })
  expect(view.queryByText('Manage roles')).toBeNull()
  expect(view.queryByRole('button', { name: 'Open menu' })).toBeNull()

  await act(async () => {
    view.rerender(page('admin'))
  })
  expect(view.getByRole('button', { name: 'Open menu' })).toBeTruthy()
  expect(view.queryByText('Manage roles')).toBeNull()
})

async function openMenu(view: ReturnType<typeof render>) {
  await act(async () => {
    fireEvent.pointerDown(view.getByRole('button', { name: 'Open menu' }), {
      button: 0,
      ctrlKey: false,
    })
  })
}

test('an administrator can reset the MFA of a user who has it enrolled', async () => {
  const view = render(
    page('admin', {
      ...listedUser,
      user: { ...listedUser.user, mfa_enabled: true },
    })
  )
  await openMenu(view)
  const item = await view.findByRole('menuitem', { name: 'Reset MFA' })
  expect(item.getAttribute('aria-disabled')).toBeNull()
})

test('the MFA reset stays visible but disabled when nothing is enrolled', async () => {
  const view = render(page('admin'))
  await openMenu(view)
  const item = await view.findByRole('menuitem', {
    name: 'Reset MFA (not enrolled)',
  })
  expect(item.getAttribute('aria-disabled')).toBe('true')
})

async function makeAdministrator(answer: () => Response) {
  const bodies: unknown[] = []
  const api = mockApi({
    'POST /users/9/roles': async (request) => {
      bodies.push(await request.json())
      return answer()
    },
  })
  const view = render(
    page('admin', {
      ...listedUser,
      roles: [{ id: 2, name: 'user', created_at: '', updated_at: '' }] as never,
    })
  )
  await openMenu(view)
  await act(async () => {
    fireEvent.click(await view.findByText('Manage roles'))
  })
  const chosen = () =>
    view
      .getAllByRole('radio')
      .map((radio) => `${radio.id}:${radio.getAttribute('aria-checked')}`)
      .sort()
  expect(chosen()).toEqual(['admin:false', 'user:true'])
  await act(async () => {
    fireEvent.click(view.getByRole('radio', { name: /admin/i }))
    await new Promise((resolve) => setTimeout(resolve, 30))
  })
  const sent = api.calls
    .filter((call) => call.method !== 'GET')
    .map((call) => `${call.method} ${call.path}`)
  api.restore()
  return { bodies, sent, chosen }
}

test('a role that waits for a second person leaves the current one in place', async () => {
  const { bodies, sent, chosen } = await makeAdministrator(() =>
    jsonResponse(
      {
        title: 'Approval Required',
        error_code: 'APPROVAL_REQUIRED',
        approval_request_id: 41,
      },
      403
    )
  )
  // Nothing is removed on its own: the one request carries the whole change.
  expect(sent).toEqual(['POST /users/9/roles'])
  expect(bodies).toEqual([{ role_type: 'admin', replace_other_roles: true }])
  expect(chosen()).toEqual(['admin:false', 'user:true'])
})

test('a changed role is shown as the server answers it', async () => {
  const { sent, chosen } = await makeAdministrator(() =>
    jsonResponse({
      ...listedUser,
      roles: [{ id: 1, name: 'admin', created_at: '', updated_at: '' }],
    })
  )
  expect(sent).toEqual(['POST /users/9/roles'])
  expect(chosen()).toEqual(['admin:true', 'user:false'])
})

test('an administrator can reset single sign-on and sign another user out everywhere', async () => {
  const view = render(page('admin'))
  await openMenu(view)
  const reset = await view.findByRole('menuitem', { name: 'Reset SSO link' })
  expect(reset.getAttribute('aria-disabled')).toBeNull()
  const signOut = view.getByRole('menuitem', { name: 'Sign out everywhere' })
  expect(signOut.getAttribute('aria-disabled')).toBeNull()

  await act(async () => {
    fireEvent.click(signOut)
  })
  expect(
    await view.findByText('Sign out every session of Listed Person?')
  ).toBeTruthy()
})
