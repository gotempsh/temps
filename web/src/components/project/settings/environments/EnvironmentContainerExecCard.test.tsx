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
import { Toaster, toast } from 'sonner'
import type { EnvironmentResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { containerExecLabel } from '@/lib/container-exec'
import { EnvironmentContainerExecCard } from './EnvironmentContainerExecCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const SETTINGS = 'PUT /projects/3/environments/8/settings'
const AVAILABILITY = 'GET /projects/3/environments/8/container-exec'

const REASON =
  'Host policy on control-plane denies `container_exec` (opening an exec session or terminal in a workload). Edit the host policy file on that machine and restart Temps there.'
const allowedHere = () =>
  jsonResponse({ denied_by_host_policy: false, reason: null })
const refusedHere = () =>
  jsonResponse({ denied_by_host_policy: true, reason: REASON })

function environment(enabled: boolean): EnvironmentResponse {
  return {
    id: 8,
    project_id: 3,
    name: 'production',
    slug: 'production',
    deployment_config: { containerExecEnabled: enabled },
  } as EnvironmentResponse
}

function renderCard(enabled: boolean, onUpdate: () => void = () => {}) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <EnvironmentContainerExecCard
        projectId={3}
        environment={environment(enabled)}
        onUpdate={onUpdate}
      />
      <Toaster />
    </QueryClientProvider>
  )
}

// #2463: nothing in the console could turn container exec on.
test('turning the switch on sends container_exec_enabled: true and refreshes the environment', async () => {
  const sent: unknown[] = []
  let updates = 0
  const api = mockApi({
    [AVAILABILITY]: allowedHere,
    [SETTINGS]: async (request) => {
      sent.push(await request.json())
      return jsonResponse(environment(true))
    },
  })
  const view = renderCard(false, () => {
    updates += 1
  })

  const toggle = view.getByRole('switch', { name: 'Allow container exec' })
  expect(toggle.getAttribute('aria-checked')).toBe('false')
  await act(async () => {
    fireEvent.click(toggle)
  })

  expect(await view.findByText('Container exec allowed')).toBeTruthy()
  expect(sent).toEqual([{ container_exec_enabled: true }])
  expect(updates).toBe(1)
  api.restore()
})

test('a refusal is reported with the server reason', async () => {
  const api = mockApi({
    [AVAILABILITY]: allowedHere,
    [SETTINGS]: () =>
      jsonResponse(
        {
          title: 'Insufficient Permissions',
          status: 403,
          detail: 'This action requires the containers:exec permission',
        },
        403
      ),
  })
  const view = renderCard(false)

  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Allow container exec' }))
  })

  await waitFor(() =>
    expect(api.called('PUT', '/projects/3/environments/8/settings')).toBe(true)
  )
  expect(await view.findByText('Failed to change container exec')).toBeTruthy()
  expect(
    await view.findByText('This action requires the containers:exec permission')
  ).toBeTruthy()
  api.restore()
})

test('an environment with exec on shows it and can turn it off', async () => {
  const sent: unknown[] = []
  const api = mockApi({
    [AVAILABILITY]: allowedHere,
    [SETTINGS]: async (request) => {
      sent.push(await request.json())
      return jsonResponse(environment(false))
    },
  })
  const view = renderCard(true)

  const toggle = view.getByRole('switch', { name: 'Allow container exec' })
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  await act(async () => {
    fireEvent.click(toggle)
  })

  expect(await view.findByText('Container exec turned off')).toBeTruthy()
  expect(sent).toEqual([{ container_exec_enabled: false }])
  api.restore()
})

// Regression: with `container_exec` denied by this server's host policy the
// card said "Allowed: anyone with containers:exec ... can open a shell" and
// the toast "Container exec allowed", while every session was refused.
test('a server whose host policy refuses exec says the setting has no effect, and why', async () => {
  const api = mockApi({ [AVAILABILITY]: refusedHere })
  const view = renderCard(true)

  expect(
    await view.findByText("This server's host policy refuses container exec")
  ).toBeTruthy()
  expect(view.getByText(new RegExp('denies `container_exec`'))).toBeTruthy()
  expect(
    view.getByText(
      'Allowed here, but refused by this server: no exec or terminal session opens'
    )
  ).toBeTruthy()
  expect(view.queryByText(/can open a shell in its containers/)).toBeNull()
  // The saved setting is still shown as it is.
  const toggle = view.getByRole('switch', { name: 'Allow container exec' })
  expect(toggle.getAttribute('aria-checked')).toBe('true')
  api.restore()
})

test('turning it on where the server refuses exec saves it and says it changes nothing', async () => {
  const sent: unknown[] = []
  let updates = 0
  const api = mockApi({
    [AVAILABILITY]: refusedHere,
    [SETTINGS]: async (request) => {
      sent.push(await request.json())
      return jsonResponse(environment(true))
    },
  })
  const view = renderCard(false, () => {
    updates += 1
  })
  expect(
    await view.findByText(
      'Off. This server also refuses container exec, so turning it on changes nothing for now'
    )
  ).toBeTruthy()

  await act(async () => {
    fireEvent.click(view.getByRole('switch', { name: 'Allow container exec' }))
  })

  expect(
    await view.findByText('Saved as allowed, but this server refuses it')
  ).toBeTruthy()
  expect(view.queryByText('Container exec allowed')).toBeNull()
  expect(sent).toEqual([{ container_exec_enabled: true }])
  expect(updates).toBe(1)
  api.restore()
})

test('turning it off is never blocked by the host policy', async () => {
  const sent: unknown[] = []
  const api = mockApi({
    [AVAILABILITY]: refusedHere,
    [SETTINGS]: async (request) => {
      sent.push(await request.json())
      return jsonResponse(environment(false))
    },
  })
  const view = renderCard(true)
  await view.findByText("This server's host policy refuses container exec")

  const toggle = view.getByRole('switch', { name: 'Allow container exec' })
  expect(toggle.hasAttribute('disabled')).toBe(false)
  await act(async () => {
    fireEvent.click(toggle)
  })

  expect(await view.findByText('Container exec turned off')).toBeTruthy()
  expect(sent).toEqual([{ container_exec_enabled: false }])
  api.restore()
})

test('a server that does not refuse exec shows no host policy notice', async () => {
  const api = mockApi({ [AVAILABILITY]: allowedHere })
  const view = renderCard(true)
  await waitFor(() =>
    expect(api.called('GET', '/projects/3/environments/8/container-exec')).toBe(
      true
    )
  )
  expect(
    await view.findByText(/can open a shell in its containers/)
  ).toBeTruthy()
  expect(
    view.queryByText("This server's host policy refuses container exec")
  ).toBeNull()
  api.restore()
})

test('a failed availability read claims nothing about the server', async () => {
  const api = mockApi({
    [AVAILABILITY]: () => jsonResponse({ title: 'Forbidden' }, 403),
  })
  const view = renderCard(true)
  await waitFor(() =>
    expect(api.called('GET', '/projects/3/environments/8/container-exec')).toBe(
      true
    )
  )
  expect(
    view.queryByText("This server's host policy refuses container exec")
  ).toBeNull()
  expect(view.getByText(/can open a shell in its containers/)).toBeTruthy()
  api.restore()
})

test('containerExecLabel', () => {
  expect(containerExecLabel(true, false)).toContain('Allowed: anyone')
  expect(containerExecLabel(false, false)).toBe(
    'Off: exec and terminal requests are refused'
  )
  expect(containerExecLabel(true, true)).toContain('refused by this server')
  expect(containerExecLabel(false, true)).toContain('changes nothing for now')
})
