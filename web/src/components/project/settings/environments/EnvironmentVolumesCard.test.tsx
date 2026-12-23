// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse, UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { EnvironmentVolumesCard } from './EnvironmentVolumesCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

function volumesCard(
  preset: string,
  sourceType: ProjectResponse['source_type'] = 'docker_image'
) {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <AuthContext.Provider
        value={{
          user: { id: 1, role: 'admin' } as unknown as UserResponse,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter>
          <EnvironmentVolumesCard
            environmentId={7}
            project={{
              preset,
              source_type: sourceType,
              hosting: 'hosted',
            }}
          />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test.each(['docker_image', 'static_files'] as const)(
  'an instance admin can prepare a %s project to mount volumes on container deploy',
  async (source) => {
    let mountingEnabled = false
    const api = mockApi({
      'GET /internal/environments/7/volumes': () =>
        jsonResponse({
          volumes: [
            { id: 1, name: 'data', attachment: { mount_path: '/data' } },
          ],
          total: 1,
          page: 1,
          page_size: 20,
        }),
      'GET /internal/environments/7/volumes/status': () =>
        jsonResponse({
          environment_id: 7,
          workload_mode: mountingEnabled ? 'enforce' : 'legacy',
          replicas: 1,
          attached: 1,
          active: mountingEnabled,
        }),
      'PUT /internal/environments/7/workload-mode': async (request) => {
        expect(await request.json()).toEqual({ workload_mode: 'enforce' })
        mountingEnabled = true
        return jsonResponse({ environment_id: 7, workload_mode: 'enforce' })
      },
    })
    const view = volumesCard(
      source === 'static_files' ? 'static' : 'dockerfile',
      source
    )
    const enable = await view.findByRole('button', {
      name: 'Enable volume mounts',
    })
    expect(view.getByText('Volume mounts disabled')).toBeDefined()
    expect(api.called('PUT', '/internal/environments/7/workload-mode')).toBe(
      false
    )

    fireEvent.click(enable)
    expect(
      await view.findByText('Mounted on the next container deployment')
    ).toBeDefined()
    expect(api.called('PUT', '/internal/environments/7/workload-mode')).toBe(
      true
    )
    expect(
      view.queryByRole('button', { name: 'Enable volume mounts' })
    ).toBeNull()
  }
)

test.each(['docker-compose', 'dockercompose'])(
  'directs %s services to Compose volumes and leaves detach available',
  async (preset) => {
    const api = mockApi({
      'GET /internal/environments/7/volumes': () =>
        jsonResponse({
          volumes: [
            { id: 1, name: 'data', attachment: { mount_path: '/data' } },
          ],
          total: 1,
          page: 1,
          page_size: 20,
        }),
    })
    const view = volumesCard(preset)
    expect(
      await view.findByText(
        'Define persistent volumes in the Compose file for this service.'
      )
    ).toBeDefined()
    expect(
      view.queryByRole('button', { name: 'Enable volume mounts' })
    ).toBeNull()
    expect(
      (view.getByRole('button', { name: 'Detach' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
    expect(api.called('GET', '/internal/environments/7/volumes/status')).toBe(
      false
    )
  }
)
