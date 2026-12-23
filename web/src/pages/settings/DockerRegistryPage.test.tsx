// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { DockerRegistryPage } from './DockerRegistryPage'

installBrowserWindow()
afterEach(cleanup)

test('changing a login keeps an unsaved registry mirror', async () => {
  let revision = 1
  const saved: unknown[] = []
  const login = {
    id: 7,
    name: 'CI robot',
    registry: 'registry.example.com',
    plain_http: false,
    username: 'robot',
    has_password: true,
    enabled: false,
    from_settings: true,
    status: 'unchecked',
    revision: 3,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  const api = mockApi({
    'GET /settings': () =>
      jsonResponse({
        registry_mirror_prefix: 'mirror.example.com/stored',
        preview_domain: 'preview.example.com',
        revision: String(revision),
      }),
    'PUT /settings': async (request) => {
      saved.push(await request.json())
      return jsonResponse({ message: 'ok' })
    },
    'GET /registry-logins': () =>
      jsonResponse({ items: [login], total: 1, page: 1, page_size: 20 }),
    'PATCH /registry-logins/7': () => {
      revision += 1
      return jsonResponse(login)
    },
  })
  const reads = () => api.calls.filter((call) => call.path === '/settings')
  const auth = {
    user: { id: 1, role: 'admin' } as unknown as UserResponse,
  } as React.ContextType<typeof AuthContext>
  const view = render(
    <QueryClientProvider client={new QueryClient()}>
      <AuthContext.Provider value={auth}>
        <BreadcrumbProvider>
          <MemoryRouter>
            <DockerRegistryPage />
          </MemoryRouter>
        </BreadcrumbProvider>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  const mirror = () => view.getByLabelText('Prefix') as HTMLInputElement
  await view.findByLabelText('Prefix')
  expect(mirror().value).toBe('mirror.example.com/stored')
  fireEvent.change(mirror(), { target: { value: 'mirror.example.com/new' } })

  const before = reads().length
  fireEvent.click(await view.findByRole('button', { name: 'Edit' }))
  fireEvent.change(view.getByLabelText('Username'), {
    target: { value: 'robot-2' },
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save login' }))
  })
  await act(() => new Promise((done) => setTimeout(done, 50)))

  expect(reads().length).toBeGreaterThan(before)
  expect(mirror().value).toBe('mirror.example.com/new')

  // It was typed over the first revision. Another admin may have changed the
  // mirror since, which the server refuses to overwrite.
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Save/ }))
  })
  await act(() => new Promise((done) => setTimeout(done, 50)))
  expect(saved).toEqual([
    expect.objectContaining({
      registry_mirror_prefix: 'mirror.example.com/new',
      expected_revision: '1',
    }),
  ])
  api.restore()
})
