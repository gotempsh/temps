// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import type { ContainerTerminalCapabilityResponse } from '@/api/client'
import { getContainerTerminalCapabilityOptions } from '@/api/client/@tanstack/react-query.gen'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { ContainerTerminal } from './ContainerTerminal'

afterEach(cleanup)

function renderTerminal(
  capability: ContainerTerminalCapabilityResponse | null,
  isRunning = true,
  runtime = 'docker'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  })
  if (capability) {
    const { queryKey } = getContainerTerminalCapabilityOptions({
      path: { project_id: 7, environment_id: 3, container_id: 'abc' },
    })
    client.setQueryData(queryKey, capability)
  }
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <ContainerTerminal
          projectId="7"
          environmentId="3"
          containerId="abc"
          isRunning={isRunning}
          runtime={runtime}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('links to the setting when container exec is off', () => {
  const setupPath =
    '/projects/app/environments?environment=3&view=settings#setting-environment-container-exec'
  renderTerminal({
    available: false,
    blocker: 'disabled_for_environment',
    reason: 'Container exec is turned off for this environment.',
    setup_path: setupPath,
  })

  expect(screen.getByText('Container exec is off')).toBeTruthy()
  expect(screen.getByRole('link').getAttribute('href')).toBe(setupPath)
})

test('explains a missing permission without offering a setting to change', () => {
  renderTerminal({
    available: false,
    blocker: 'permission_required',
    reason: 'Opening a terminal requires the containers:exec permission.',
    setup_path: null,
  })

  expect(screen.getByText(/containers:exec permission/)).toBeTruthy()
  expect(screen.queryByRole('link')).toBeNull()
})

test('a stopped container asks to be started instead of failing to connect', () => {
  renderTerminal(null, false)

  expect(screen.getByText('Container is not running')).toBeTruthy()
})

test('a microVM says it cannot be entered', () => {
  renderTerminal(null, true, 'firecracker')

  expect(screen.getByText('Terminals need a Docker container')).toBeTruthy()
  expect(screen.getByText(/Firecracker microVM/)).toBeTruthy()
})
