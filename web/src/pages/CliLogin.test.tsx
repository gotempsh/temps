// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { CliLogin } from './CliLogin'

installBrowserWindow()

afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

test.each(['pending', 'approved', 'denied'] as const)(
  'uses app language and shows the requesting client for a %s request when relevant',
  async (status) => {
    mockApi({
      'GET /auth/cli/device/lookup': () =>
        jsonResponse({ client_name: 'Example App', status }),
    })
    const view = render(
      <QueryClientProvider client={new QueryClient()}>
        <AuthContext.Provider
          value={{
            user: null,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <MemoryRouter initialEntries={['/cli-login/ABCD-1234']}>
            <Routes>
              <Route path="/cli-login/:userCode" element={<CliLogin />} />
            </Routes>
          </MemoryRouter>
        </AuthContext.Provider>
      </QueryClientProvider>
    )

    expect(view.getByText('Authorize this app?')).toBeDefined()
    expect(
      await view.findByText(
        {
          pending: 'Example App',
          approved: 'You can close this tab and return to the app.',
          denied: 'The app was denied access to your account.',
        }[status]
      )
    ).toBeDefined()
    expect(view.queryByText(/terminal|CLI/)).toBeNull()
  }
)
