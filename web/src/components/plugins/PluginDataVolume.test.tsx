// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import type { ServicePluginResponse } from '@/api/client/types.gen'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import {
  fakeVolume,
  fakeVolumes,
  type FakeVolumesOptions,
} from '@/test/fake-volumes'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { SignedIn } from '@/test/signed-in'
import { PluginDataVolume } from './PluginDataVolume'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
  spyOn(toast, 'success').mockRestore()
  spyOn(toast, 'error').mockRestore()
})

const plugin = (
  overrides: Partial<ServicePluginResponse> = {}
): ServicePluginResponse => ({
  name: 'reports',
  state: 'running',
  stops_when_idle: false,
  project_id: 7,
  environment_id: 9,
  service_name: 'Reports',
  service_slug: 'reports',
  environment_name: 'production',
  tier: 'community',
  own_storage: [],
  ...overrides,
})

function show(
  options: FakeVolumesOptions = {},
  { role = 'admin', shown = plugin() } = {}
) {
  const environment = fakeVolumes(9, options)
  const api = mockApi(environment.routes)
  const view = render(
    <QueryClientProvider client={createAppQueryClient()}>
      <MemoryRouter>
        <SignedIn role={role}>
          <PluginDataVolume plugin={shown} />
        </SignedIn>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { view, api, environment }
}

test('a plugin without a volume says its files are lost on every update', async () => {
  const { view } = show()
  await view.findByText(
    'Files in /data are lost on every update: no volume is mounted there'
  )
  expect(view.getByRole('button', { name: 'Keep files' })).toBeTruthy()
})

test('one click gives the plugin a volume and says what the next deployment does', async () => {
  const announced = spyOn(toast, 'success').mockImplementation(() => 'id')
  const { view, environment } = show()
  fireEvent.click(await view.findByRole('button', { name: 'Keep files' }))

  await view.findByText(/The next deployment mounts the volume data at \/data/)
  expect(view.queryByRole('button', { name: 'Keep files' })).toBeNull()
  expect(environment.volumes).toMatchObject([
    { name: 'data', attachment: { mount_path: '/data', read_only: false } },
  ])
  expect(environment.mode()).toBe('enforce')
  // What is lost once is said when it is decided, not found out afterwards.
  expect(announced).toHaveBeenCalledWith('Volume data attached at /data', {
    description:
      'The next deployment of Reports mounts it. What the plugin stored before that deployment is not carried over.',
  })
  expect(view.getByRole('link', { name: 'Volumes' }).getAttribute('href')).toBe(
    '/projects/reports/environments?environment=9'
  )
})

test('a volume a deployment has mounted keeps the files, with nothing to do', async () => {
  const { view, api } = show({
    mode: 'enforce',
    volumes: [fakeVolume(4, 'data', '/data', { node_id: 0 })],
  })
  await view.findByText(/Files in \/data are kept on the volume data/)
  expect(view.queryByRole('button')).toBeNull()
  expect(api.calls.every(({ method }) => method === 'GET')).toBe(true)
})

test('a volume that deployments cannot mount says why and where to fix it', async () => {
  const { view } = show({
    mode: 'legacy',
    volumes: [fakeVolume(4, 'data', '/data')],
  })
  await view.findByText(
    /deployments fail until it can be mounted: This environment's deployments do not mount volumes yet\./
  )
  expect(
    view.getByRole('link', { name: 'Open environment' }).getAttribute('href')
  ).toBe('/projects/reports/environments?environment=9')
})

test('a volume that would not be mounted is refused with the reason, and nothing is left attached', async () => {
  const announced = spyOn(toast, 'error').mockImplementation(() => 'id')
  const { view, environment } = show({ replicas: 2 })
  fireEvent.click(await view.findByRole('button', { name: 'Keep files' }))

  const alert = await view.findByRole('alert')
  expect(alert.textContent).toContain('runs 2 replicas')
  expect(alert.textContent).toContain('Nothing was changed.')
  expect(announced).toHaveBeenCalledWith('The volume would not be mounted', {
    description: expect.stringContaining('runs 2 replicas'),
  })
  expect(environment.volumes).toEqual([])
  expect(environment.mode()).toBe('legacy')
  // Still without a volume, and still offered.
  expect(view.getByRole('button', { name: 'Keep files' })).toBeTruthy()
})

test('nobody but an administrator asks about volumes', async () => {
  const { view, api } = show({}, { role: 'user' })
  await waitFor(() => expect(view.container.textContent).toBe(''))
  expect(api.calls).toEqual([])
})

test('a plugin whose service is gone says nothing about files', () => {
  const { view, api } = show({}, { shown: plugin({ environment_id: null }) })
  expect(view.container.textContent).toBe('')
  expect(api.calls).toEqual([])
})

test('a state that cannot be read is said instead of guessed', async () => {
  const api = mockApi({
    'GET /internal/environments/9/volumes': () =>
      jsonResponse({ title: 'Unavailable' }, 503),
    'GET /internal/environments/9/volumes/status': () =>
      jsonResponse({ title: 'Unavailable' }, 503),
  })
  const view = render(
    <QueryClientProvider client={createAppQueryClient()}>
      <MemoryRouter>
        <SignedIn role="admin">
          <PluginDataVolume plugin={plugin()} />
        </SignedIn>
      </MemoryRouter>
    </QueryClientProvider>
  )
  await view.findByText(
    'Whether its files in /data are kept could not be read.'
  )
  expect(view.queryByRole('button')).toBeNull()
  api.restore()
})
