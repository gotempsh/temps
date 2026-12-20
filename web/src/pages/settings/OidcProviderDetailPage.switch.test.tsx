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
import { MemoryRouter, Route, Routes, useNavigate } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { OidcProviderDetailPage } from './OidcProviderDetailPage'

installBrowserWindow()
afterEach(cleanup)

function provider(id: number, name: string) {
  return {
    id,
    name,
    template: 'generic',
    issuer_url: `https://idp-${id}.example.test`,
    client_id: 'console',
    client_secret: '***',
    scopes: 'openid email profile',
    default_role: 'user',
    role_claim: '',
    group_claim: '',
    enabled: true,
    jit_provisioning: true,
    managed_by_cloud: false,
    trust_idp_email: false,
    confirm_privileged_roles: true,
  }
}

/** Moves the route the way the browser's history would. */
function Navigator() {
  const navigate = useNavigate()
  return (
    <button
      type="button"
      onClick={() => void navigate('/settings/auth/oidc/7')}
    >
      Open the second provider
    </button>
  )
}

function confirmSwitch(view: ReturnType<typeof render>) {
  return view.container.querySelector<HTMLButtonElement>(
    '#oidc-confirm-privileged-roles'
  )!
}

test("a save that finishes after moving to another provider leaves that provider's changes alone", async () => {
  let finishFirstSave: () => void = () => {}
  const bodies: Record<number, Record<string, unknown>> = {}
  mockApi({
    'GET /admin/oidc/providers': () =>
      jsonResponse([provider(8, 'First SSO'), provider(7, 'Second SSO')]),
    'PATCH /admin/oidc/providers/8': async (request) => {
      bodies[8] = await request.json()
      await new Promise<void>((resolve) => {
        finishFirstSave = resolve
      })
      return jsonResponse(provider(8, 'First SSO'))
    },
    'PATCH /admin/oidc/providers/7': async (request) => {
      bodies[7] = await request.json()
      return jsonResponse(provider(7, 'Second SSO'))
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={['/settings/auth/oidc/8']}>
          <Navigator />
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

  // Turn off confirmation on the first provider and save; the save hangs.
  await waitFor(() => expect(confirmSwitch(view)).toBeTruthy())
  await act(async () => {
    fireEvent.click(confirmSwitch(view))
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() => expect(bodies[8]).toBeTruthy())
  expect(bodies[8].confirm_privileged_roles).toBe(false)

  // Move to the second provider, then let the first save finish.
  await act(async () => {
    fireEvent.click(
      view.getByRole('button', { name: 'Open the second provider' })
    )
  })
  await waitFor(() =>
    expect(
      (view.container.querySelector('#oidc-issuer') as HTMLInputElement).value
    ).toBe('https://idp-7.example.test')
  )
  await act(async () => {
    finishFirstSave()
  })
  await waitFor(() =>
    expect(confirmSwitch(view).getAttribute('aria-checked')).toBe('true')
  )

  // The same change on the second provider is still a change to send.
  await act(async () => {
    fireEvent.click(confirmSwitch(view))
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() => expect(bodies[7]).toBeTruthy())
  expect(bodies[7].confirm_privileged_roles).toBe(false)
})
