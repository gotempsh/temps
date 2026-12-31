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
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { NodesPage } from './NodesPage'

installBrowserWindow()
afterEach(cleanup)

function renderPage() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <AuthContext.Provider
      value={{
        user: { id: 1, role: 'admin' } as UserResponse,
        isLoading: false,
        error: null,
        logout: async () => {},
        refetch: () => {},
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <BreadcrumbProvider>
            <NodesPage />
          </BreadcrumbProvider>
        </MemoryRouter>
      </QueryClientProvider>
    </AuthContext.Provider>
  )
}

test('a join token is generated once the second factor is given', async () => {
  let asked = 0
  let verified = false
  mockApi({
    'GET /internal/nodes': () => jsonResponse({ nodes: [], total: 0 }),
    'GET /settings/join-token/status': () => jsonResponse({ has_token: false }),
    'POST /auth/step-up': () => {
      verified = true
      return jsonResponse({ expires_at: '2030-01-01T00:00:00Z' })
    },
    'POST /settings/join-token/generate': () => {
      asked += 1
      return verified
        ? jsonResponse({ token: 'example-join-token' })
        : jsonResponse(
            {
              title: 'Additional Verification Required',
              error_code: 'STEP_UP_REQUIRED',
              mfa_setup_required: false,
            },
            428
          )
    },
  })
  const view = renderPage()
  const others = await waitFor(() =>
    view.getByRole('button', { name: 'Other ways to add a node' })
  )
  await act(async () => {
    fireEvent.click(others)
  })
  // The page offers it next to the warning and again in the join steps.
  const [generate] = await waitFor(() =>
    view.getAllByRole('button', { name: 'Generate join token' })
  )
  await act(async () => {
    fireEvent.click(generate)
  })
  const dialog = await waitFor(() => view.getByRole('dialog'))
  expect(asked).toBe(1)
  expect(view.queryByText('Save this token now')).toBeNull()
  await act(async () => {
    fireEvent.change(dialog.querySelector('input')!, {
      target: { value: '123456' },
    })
  })
  await act(async () => {
    fireEvent.click(within(dialog).getByRole('button', { name: /verify/i }))
  })
  await waitFor(() =>
    expect(view.queryByText('Save this token now')).not.toBeNull()
  )
  expect(asked).toBe(2)
})
