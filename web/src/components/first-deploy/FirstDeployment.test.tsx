// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { FirstDeployment } from './FirstDeployment'

installBrowserWindow()

const happyDom = (globalThis as { happyDOM?: { setURL(url: string): void } })
  .happyDOM

afterEach(() => {
  cleanup()
  happyDom?.setURL('http://localhost/')
})

const project = {
  id: 7,
  slug: 'hello',
  name: 'hello',
  source_type: 'manual',
} as unknown as ProjectResponse

const deployment = (id: number, status: string, extra = {}) => ({
  id,
  project_id: 7,
  environment_id: 3,
  status,
  is_current: status === 'completed',
  created_at: new Date().toISOString(),
  url: 'hello-1.example.test',
  environment: {
    id: 3,
    name: 'production',
    slug: 'production',
    domains: ['hello.example.test'],
    primary_url: 'https://hello.example.test',
    primary_extent: 'internet',
  },
  ...extra,
})

function show(deployments: unknown[], props = {}) {
  const api = mockApi({
    'GET /projects/7/deployments': () =>
      jsonResponse({ deployments, total: deployments.length }),
    'GET /projects/7/deployments/1/jobs': () =>
      jsonResponse({
        total: 1,
        jobs: [
          { id: 1, job_id: 'b', job_type: 'BuildImageJob', status: 'running' },
        ],
      }),
    'GET /projects/7/environments': () => jsonResponse([]),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <FirstDeployment project={project} {...props} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { api, view }
}

test('a first deployment says what it is doing in plain words', async () => {
  const { view } = show([deployment(1, 'running')])
  await view.findByText('Deploying your app')
  await view.findByText('Build your app')
  expect(view.queryByRole('link', { name: /Open app/ })).toBeNull()
})

test('while it deploys, a browser that could not open the app says so', async () => {
  happyDom?.setURL('http://192.168.1.20:8080/projects/hello')
  const local = deployment(1, 'running')
  local.environment.primary_url = 'http://hello.localho.st:8080'
  local.environment.primary_extent = 'this_computer'
  const { view } = show([local])
  await view.findByText(/open only on the computer Temps runs on/)
  cleanup()

  const reachable = show([deployment(1, 'running')])
  await reachable.view.findByText('Deploying your app')
  expect(reachable.view.container.textContent).not.toContain(
    'open only on the computer'
  )
})

test('once live there is one link that opens the app', async () => {
  const { view } = show([
    deployment(1, 'completed', { finished_at: new Date().toISOString() }),
  ])
  await view.findByText('Your app is live')
  expect(
    view.getByRole('link', { name: /Open app/ }).getAttribute('href')
  ).toBe('https://hello.example.test')
})

test('a paused app is not said to be deploying, and a resumed one is live', async () => {
  const finished_at = new Date().toISOString()
  const paused = show([deployment(1, 'paused', { finished_at })])
  await waitFor(() =>
    expect(paused.api.called('GET', '/projects/7/deployments')).toBe(true)
  )
  expect(paused.view.container.textContent).toBe('')
  cleanup()

  const { view } = show([deployment(1, 'deployed', { finished_at })])
  await view.findByText('Your app is live')
  expect(view.queryByText('Deploying your app')).toBeNull()
})

test('a failure says what went wrong and what to do, unless the page already does', async () => {
  const failed = deployment(1, 'failed', {
    failure: {
      title: 'Your app is not listening on port 3000',
      remediation: 'Set the port your app listens on.',
      settings_section: null,
    },
  })
  const { view } = show([failed])
  await view.findByText(/not listening on port 3000/)
  expect(view.getByText('Set the port your app listens on.')).toBeTruthy()
  cleanup()

  const quiet = show([failed], { showFailure: false })
  await waitFor(() =>
    expect(quiet.api.called('GET', '/projects/7/deployments')).toBe(true)
  )
  expect(quiet.view.container.textContent).toBe('')
})

test('a project that has been live before shows nothing of this', async () => {
  const { api, view } = show([
    deployment(2, 'running'),
    deployment(1, 'completed'),
  ])
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/deployments')).toBe(true)
  )
  expect(view.container.textContent).toBe('')
})

test('a page about another environment does not show this one', async () => {
  const running = [deployment(1, 'running')]
  const other = show(running, { environmentId: 4 })
  await waitFor(() =>
    expect(other.api.called('GET', '/projects/7/deployments')).toBe(true)
  )
  expect(other.view.container.textContent).toBe('')
  cleanup()

  const { view } = show(running, { environmentId: 3 })
  await view.findByText('Deploying your app')
})

test('progress that cannot be loaded says so, and can be asked for again', async () => {
  let down = true
  mockApi({
    'GET /projects/7/deployments': () =>
      jsonResponse({ deployments: [deployment(1, 'running')], total: 1 }),
    'GET /projects/7/deployments/1/jobs': () =>
      down
        ? jsonResponse({ title: 'Error', detail: 'Database is down' }, 500)
        : jsonResponse({
            total: 1,
            jobs: [
              {
                id: 1,
                job_id: 'b',
                job_type: 'BuildImageJob',
                status: 'running',
              },
            ],
          }),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <FirstDeployment project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  await view.findByText('The progress of this deployment could not be loaded')
  expect(view.getByText(/Database is down/)).toBeTruthy()
  expect(view.queryByRole('status', { name: /Loading/ })).toBeNull()
  down = false
  fireEvent.click(view.getByRole('button', { name: 'Try again' }))
  await view.findByText('Build your app')
})
