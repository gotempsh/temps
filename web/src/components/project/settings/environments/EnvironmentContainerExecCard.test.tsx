// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import type { EnvironmentResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EnvironmentContainerExecCard } from './EnvironmentContainerExecCard'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const SETTINGS = 'PUT /projects/3/environments/8/settings'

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
