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
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SecurityPage } from './SecurityPage'

installBrowserWindow()
afterEach(cleanup)

test('the session lifetime cannot be edited while a save is in flight', async () => {
  // The save reads the stored settings before it writes; holding that read
  // keeps the save in flight.
  let saving = false
  let finishSave: () => void = () => {}
  mockApi({
    'GET /settings': async () => {
      if (saving) {
        await new Promise<void>((resolve) => {
          finishSave = resolve
        })
      }
      return jsonResponse({ session_lifetime_hours: 168 })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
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
        <BreadcrumbProvider>
          <MemoryRouter initialEntries={['/settings/security']}>
            <SecurityPage />
          </MemoryRouter>
        </BreadcrumbProvider>
      </QueryClientProvider>
    </AuthContext.Provider>
  )
  const lifetime = () =>
    view.container.querySelector<HTMLInputElement>('#session-lifetime-hours')!
  await waitFor(() => expect(lifetime().value).toBe('168'))
  expect(lifetime().readOnly).toBe(false)

  await act(async () => {
    fireEvent.change(lifetime(), { target: { value: '12' } })
  })
  saving = true
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  // An edit typed now would be dropped by the reset after the save.
  await waitFor(() => expect(lifetime().readOnly).toBe(true))
  // The field is still part of the form: read-only, not disabled.
  expect(lifetime().disabled).toBe(false)

  await act(async () => {
    finishSave()
  })
  await waitFor(() => expect(lifetime().readOnly).toBe(false))
})
