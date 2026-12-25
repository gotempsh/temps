// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { toast } from 'sonner'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { OidcProviderDetailPage } from './OidcProviderDetailPage'

installBrowserWindow()
afterEach(cleanup)

const PROVIDER = {
  id: 8,
  name: 'Example SSO',
  template: 'generic',
  issuer_url: 'https://idp.example.test',
  client_id: 'console',
  client_secret: '***',
  scopes: 'openid email profile',
  default_role: 'user',
  role_claim: 'roles',
  group_claim: 'groups',
  enabled: true,
  jit_provisioning: true,
  managed_by_cloud: false,
  trust_idp_email: false,
  confirm_privileged_roles: true,
}

/**
 * Opens the editor; each PATCH that does not accept the unlink is refused,
 * with `hold` only once `answer` is called.
 */
async function openEditor(
  appWideError = () => {},
  hold = false,
  heldAdmins = 0,
  refusal?: Record<string, unknown> & { status: number }
) {
  const bodies: Record<string, unknown>[] = []
  let answer = () => {}
  const held = hold
    ? new Promise<void>((resolve) => {
        answer = resolve
      })
    : undefined
  mockApi({
    'GET /admin/oidc/providers': () => jsonResponse([PROVIDER]),
    'PATCH /admin/oidc/providers/8': async (request) => {
      const body = (await request.json()) as Record<string, unknown>
      bodies.push(body)
      await held
      if (refusal) return jsonResponse(refusal, refusal.status)
      return body.unlink_users === true
        ? jsonResponse({ ...PROVIDER, issuer_url: body.issuer_url })
        : jsonResponse(
            {
              type: 'https://temps.sh/probs/oidc-provider-change-unlinks-users',
              title: 'Users Would Be Unlinked',
              status: 409,
              detail: 'Nothing was saved.',
              linked_users: 3,
              held_admins: heldAdmins,
            },
            409
          )
    },
  })
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false, onError: appWideError },
    },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={['/settings/auth/oidc/8']}>
          <Routes>
            <Route
              path="/settings/auth/oidc/:providerId"
              element={<OidcProviderDetailPage />}
            />
          </Routes>
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
  const issuer = await waitFor(() => {
    const input = view.container.querySelector<HTMLInputElement>('#oidc-issuer')
    expect(input).toBeTruthy()
    return input!
  })
  await act(async () => {
    fireEvent.change(issuer, {
      target: { value: 'https://new-idp.example.test' },
    })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  return { view, bodies, answer, client }
}

test('an issuer change that unlinks users is saved only once accepted', async () => {
  const { view, bodies } = await openEditor()
  expect(await view.findByText('Unlink 3 users?')).toBeTruthy()
  expect(bodies).toHaveLength(1)
  expect(bodies[0].unlink_users).toBeUndefined()

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save and unlink' }))
  })
  await waitFor(() => expect(bodies).toHaveLength(2))
  expect(bodies[1]).toMatchObject({
    issuer_url: 'https://new-idp.example.test',
    unlink_users: true,
  })
  await waitFor(() => expect(view.queryByRole('alertdialog')).toBeNull())
})

test('cancelling the unlink saves nothing and keeps the edit', async () => {
  const { view, bodies } = await openEditor()
  const dialog = await view.findByRole('alertdialog')
  const cancel = [...dialog.querySelectorAll('button')].find(
    (button) => button.textContent === 'Cancel'
  )!
  await act(async () => {
    fireEvent.click(cancel)
  })
  await waitFor(() => expect(view.queryByRole('alertdialog')).toBeNull())
  expect(bodies).toHaveLength(1)
  expect(
    view.container.querySelector<HTMLInputElement>('#oidc-issuer')!.value
  ).toBe('https://new-idp.example.test')
})

test('the unlink question is not announced as a failure as well', async () => {
  // The app shows a toast for a failed mutation that does not handle it.
  const appWideError = mock(() => {})
  const { view } = await openEditor(appWideError)
  expect(await view.findByText('Unlink 3 users?')).toBeTruthy()
  expect(appWideError).not.toHaveBeenCalled()
})

test('a save refused after leaving the page is announced', async () => {
  const error = spyOn(toast, 'error').mockImplementation(() => '')
  try {
    const { view, bodies, answer } = await openEditor(undefined, true)
    await waitFor(() => expect(bodies).toHaveLength(1))
    expect(error).not.toHaveBeenCalled()
    view.unmount()
    answer()
    await waitFor(() => expect(error).toHaveBeenCalledTimes(1))
    expect(error.mock.calls[0]).toEqual([
      'The SSO provider was not saved',
      { description: 'Nothing was saved.' },
    ])
  } finally {
    error.mockRestore()
  }
})

test('a save held for a second person is not announced as not saved', async () => {
  const error = spyOn(toast, 'error').mockImplementation(() => '')
  try {
    const { view, bodies, answer, client } = await openEditor(
      undefined,
      true,
      0,
      {
        title: 'Approval Required',
        status: 403,
        detail: 'Another administrator has to approve this change.',
        error_code: 'APPROVAL_REQUIRED',
      }
    )
    await waitFor(() => expect(bodies).toHaveLength(1))
    view.unmount()
    answer()
    // Refused by now: the app-wide notice says that it waits for approval.
    await waitFor(() =>
      expect(client.getMutationCache().getAll()[0]?.state.status).toBe('error')
    )
    expect(error).not.toHaveBeenCalled()
  } finally {
    error.mockRestore()
  }
})

test('the question says which administrators will not link again by themselves', async () => {
  const { view } = await openEditor(undefined, false, 2)
  const dialog = await view.findByRole('alertdialog')
  expect(dialog.textContent).toContain('2 of them are administrators')
  expect(dialog.textContent).toContain('resets their SSO link')
})

test('without such administrators the question does not mention them', async () => {
  const { view } = await openEditor()
  const dialog = await view.findByRole('alertdialog')
  expect(dialog.textContent).not.toContain('administrator')
})
