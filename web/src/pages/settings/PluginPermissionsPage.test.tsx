// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import { toast } from 'sonner'
import type {
  PluginGrantsResponse,
  ServicePluginResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { PluginPermissionsPage } from './PluginPermissionsPage'
import { PluginUpdatePage } from './PluginUpdatePage'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
})

const grants = (
  granted: Pick<
    PluginGrantsResponse['api_permissions'][number],
    'granted' | 'project_ids'
  > = { granted: false }
): PluginGrantsResponse => ({
  actor: { id: 'actor-1', name: 'reports', active: true },
  ai: {
    configured: true,
    daily_call_limit: 100,
    max_output_tokens: 1024,
    max_prompt_bytes: 65536,
    setup_path: '/settings/ai-providers',
  },
  permissions: ['projects_read'],
  requested_permissions: ['projects_read'],
  limitable_permissions: ['projects_read'],
  permission_projects: [],
  api_permissions: [
    {
      permission: 'vulnerability_scans:read',
      reason: 'Lists open findings',
      kind: 'per_project',
      ...granted,
    },
  ],
  write_areas: [],
  public_paths: [],
  events: [],
  outbound_network: {
    profile: 'open',
    detail: 'Anything.',
    settings_path: '/settings/network-policy',
  },
})

function Where() {
  return <output data-testid="where">{useLocation().pathname}</output>
}

function mount(path: string, role = 'admin') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user: { id: 1, role } as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <BreadcrumbProvider>
          <MemoryRouter initialEntries={[path]}>
            <Where />
            <Routes>
              <Route
                path="/settings/plugins/:name/permissions"
                element={<PluginPermissionsPage />}
              />
              <Route
                path="/settings/plugins/:name/update"
                element={<PluginUpdatePage />}
              />
              <Route path="*" element={null} />
            </Routes>
          </MemoryRouter>
        </BreadcrumbProvider>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('permissions are a page: one is allowed for a chosen service and saved', async () => {
  spyOn(toast, 'success').mockImplementation(() => 'id')
  let sent: unknown
  mockApi({
    'GET /x/plugins/reports/grants': () => jsonResponse(grants()),
    'GET /projects': () =>
      jsonResponse({
        projects: [{ id: 7, name: 'storefront', slug: 'storefront' }],
        total: 1,
      }),
    'PUT /x/plugins/reports/grants': async (request) => {
      sent = await request.json()
      return jsonResponse(grants({ granted: true, project_ids: [7] }))
    },
  })
  const view = mount('/settings/plugins/reports/permissions')
  expect(view.queryByRole('dialog')).toBeNull()
  expect(view.getByRole('heading', { level: 1 }).textContent).toBe(
    'Permissions for reports'
  )
  const group = await view.findByRole('radiogroup', {
    name: 'Access: Read vulnerability scans',
  })
  const saveButton = () =>
    view.getByRole('button', { name: 'Save permissions' }) as HTMLButtonElement
  expect(saveButton().disabled).toBe(true)
  fireEvent.click(
    Array.from(group.querySelectorAll('button')).find(
      (button) => button.textContent === 'Chosen services'
    )!
  )

  // Limited, with nothing chosen: said, and not sent.
  fireEvent.click(saveButton())
  expect((await view.findByRole('alert')).textContent).toContain(
    'Choose at least one service for “Read vulnerability scans”'
  )
  expect(sent).toBeUndefined()

  fireEvent.click(await view.findByLabelText('storefront'))
  fireEvent.click(saveButton())
  await waitFor(() => expect(sent).toBeDefined())
  expect(sent).toMatchObject({
    permissions: ['projects_read'],
    api_permissions: [
      { permission: 'vulnerability_scans:read', project_ids: [7] },
    ],
    permission_projects: [],
  })
  // Saved: the page stays, with nothing left to save.
  await waitFor(() => expect(saveButton().disabled).toBe(true))
  expect(view.getByText('1 service chosen.')).toBeTruthy()
})

test('what could not be read is not shown as not allowed', async () => {
  mockApi({
    'GET /x/plugins/reports/grants': () =>
      jsonResponse({ title: 'Broken' }, 500),
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
  })
  const view = mount('/settings/plugins/reports/permissions')
  expect(await view.findByRole('button', { name: /retry/i })).toBeTruthy()
  expect(view.queryByText('Data it asks to read')).toBeNull()
})

test('only an administrator reads or changes them', () => {
  let reads = 0
  mockApi({
    'GET /x/plugins/reports/grants': () => {
      reads++
      return jsonResponse(grants())
    },
  })
  const view = mount('/settings/plugins/reports/permissions', 'user')
  expect(view.getByText(/Only an administrator/)).toBeTruthy()
  expect(reads).toBe(0)
})

test('an update is reviewed on its page, and one that asks for more ends on the permissions', async () => {
  spyOn(toast, 'success').mockImplementation(() => 'id')
  const difference = {
    version_from: '1.0.0',
    version_to: '1.1.0',
    added_permissions: [],
    removed_permissions: [],
    added_api_permissions: [
      { permission: 'emails:read', reason: 'Counts bounces' },
    ],
    removed_api_permissions: [],
    added_capabilities: [],
    added_public_paths: [],
    added_events: [],
    asks_for_more: true,
  }
  mockApi({
    'GET /x/plugins/services': () =>
      jsonResponse({
        configured: true,
        plugins: [
          {
            name: 'reports',
            state: 'update_waiting',
            pinned_deployment_id: 41,
            pending_update: {
              deployment_id: 42,
              review: 'review-42',
              since: '2026-11-28T10:00:00Z',
              difference,
            },
          } as unknown as ServicePluginResponse,
        ],
        total: 1,
        page: 1,
        page_size: 100,
        retired: [],
      }),
    'POST /x/plugins/reports/update/approve': () =>
      jsonResponse({
        name: 'reports',
        version: '1.1.0',
        deployment_id: 42,
        difference,
      }),
    'GET /x/plugins/reports/grants': () => jsonResponse(grants()),
    'GET /projects': () => jsonResponse({ projects: [], total: 0 }),
  })
  const view = mount('/settings/plugins/reports/update')
  expect(await view.findByText('Read emails: Counts bounces')).toBeTruthy()
  expect(view.queryByRole('dialog')).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Approve update' }))
  await waitFor(() =>
    expect(view.getByTestId('where').textContent).toBe(
      '/settings/plugins/reports/permissions'
    )
  )
})
