// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import type { ComponentProps } from 'react'
import { MemoryRouter } from 'react-router'
import { Toaster, toast } from 'sonner'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ImagePolicyPage } from './ImagePolicyPage'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

type Auth = NonNullable<ComponentProps<typeof AuthContext.Provider>['value']>

function renderPage(role: string) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const auth = { user: { id: 1, role } } as unknown as Auth
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <AuthContext.Provider value={auth}>
          <BreadcrumbProvider>
            <ImagePolicyPage />
            <Toaster />
          </BreadcrumbProvider>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('an administrator turns the rule on, from the revision that was read', async () => {
  const sent: unknown[] = []
  const api = mockApi({
    'GET /image-policy': () =>
      jsonResponse({ require_digest: false, revision: 2 }),
    'PUT /image-policy': async (request) => {
      sent.push(await request.json())
      return jsonResponse({ require_digest: true, revision: 3 })
    },
  })
  const view = renderPage('admin')

  const toggle = await view.findByRole('switch')
  await act(async () => {
    fireEvent.click(toggle)
  })

  expect(await view.findByText('Digests required')).toBeTruthy()
  expect(sent).toEqual([{ require_digest: true, expected_revision: 2 }])
  expect(view.getByRole('switch').getAttribute('aria-checked')).toBe('true')
  api.restore()
})

test('anyone else reads the rule and learns who can change it', async () => {
  const api = mockApi({
    'GET /image-policy': () =>
      jsonResponse({ require_digest: true, revision: 2 }),
  })
  const view = renderPage('user')

  const toggle = await view.findByRole('switch')
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  expect((toggle as HTMLButtonElement).disabled).toBe(true)
  expect(
    view.getByText('Only an instance administrator can change this.')
  ).toBeTruthy()
  api.restore()
})
