// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import { ShipStep } from './ShipStep'

installBrowserWindow()
afterEach(cleanup)

// The server's clock when the step first lists projects.
const OPENED = 'Thu, 26 Nov 2026 10:00:00 GMT'
const BEFORE = '2026-11-01T00:00:00Z'
const AFTER = '2026-11-26T10:00:05Z'
const project = (id: number, name: string, created_at = BEFORE) => ({
  id,
  name,
  slug: name,
  created_at,
})

/** The step's query string, where it keeps the sample it follows. */
function Search() {
  return <output aria-label="Search">{useLocation().search}</output>
}

function renderStep(
  client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  }),
  onContinue: () => void = () => {},
  entry = '/welcome'
) {
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[entry]}>
        <Routes>
          <Route
            path="/welcome"
            element={
              <>
                <ShipStep onContinue={onContinue} />
                <Search />
              </>
            }
          />
          <Route path="/projects/new" element={<p>New project page</p>} />
          <Route path="/projects/:slug" element={<p>Project page</p>} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { view, client }
}

function mock(
  status: 'connected' | 'missing',
  projects: () => unknown[],
  /** Each environment's current (live) deployment, by project. */
  current: Record<number, (number | null)[]> = { 2: [1], 3: [1] },
  extra: Parameters<typeof mockApi>[0] = {}
) {
  const patches: unknown[] = []
  const listed: (string | null)[] = []
  const environmentsOf = (id: number) => () =>
    jsonResponse(
      (current[id] ?? []).map((deployment, i) => ({
        id: i + 1,
        project_id: id,
        name: i === 0 ? 'production' : `preview-${i}`,
        current_deployment_id: deployment,
      }))
    )
  const api = mockApi({
    ...extra,
    'GET /projects/2/environments': environmentsOf(2),
    'GET /projects/3/environments': environmentsOf(3),
    'GET /api-keys/ai-harness/status': () =>
      jsonResponse({ status, reason: null, connected_via: null }),
    'GET /projects': (request) => {
      listed.push(new URL(request.url).searchParams.get('sort'))
      const response = jsonResponse({
        projects: projects(),
        page: 1,
        per_page: 20,
        total: 0,
      })
      response.headers.set('Date', OPENED)
      return response
    },
    'PATCH /settings/onboarding': async (request) => {
      patches.push(await request.json())
      return jsonResponse({ done: [], later: [] })
    },
  })
  return { api, patches, listed }
}

test('with an agent connected, it leads, and the operator opens the new project their agent made', async () => {
  let list = [project(1, 'existing')]
  const { api, patches, listed } = mock('connected', () => list)
  const { view, client } = renderStep()

  const agent = await view.findByRole('radio', { name: /Ask your agent/ })
  // Newest first: a never-deployed project would sort past the first page.
  expect(listed[0]).toBe('created')
  await view.findByText('Recommended')
  expect(agent.getAttribute('aria-checked')).toBe('true')
  expect(
    view.getByRole('region', { name: 'Prompt for your agent' }).textContent
  ).toContain(
    `Help me put my first app live on my Temps server at ${window.location.origin}.`
  )
  await view.findByText('Waiting for a new project…')
  const open = view.getByRole('button', { name: 'Open the project' })
  expect(open.getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(open)
  expect(patches).toEqual([])

  // A project that was already there is not offered; a new one is, without
  // claiming the agent made it.
  list = [project(2, 'my-app', AFTER), ...list]
  await act(() => client.refetchQueries())
  await view.findByText(/New since this step opened/)
  expect(view.queryByText(/Your agent created/)).toBeNull()
  expect(view.queryByRole('button', { name: 'Open existing' })).toBeNull()
  // The label stays short; the project's name is beside it and in its name.
  const openNew = view.getByRole('button', { name: 'Open my-app' })
  expect(openNew.textContent).toBe('Open')
  fireEvent.click(openNew)
  await view.findByText('Project page')
  expect(patches).toEqual([{ done: ['app'], completed: true }])
  api.restore()
})

test('returning to the step, a project created while away is not new: the list from the last visit is no baseline', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  // What the last visit listed, still cached.
  client.setQueryData(
    ['welcome', 'ship', 'projects'],
    {
      list: [project(1, 'existing')],
      serverDate: 'Thu, 26 Nov 2026 09:00:00 GMT',
    },
    { updatedAt: Date.now() - 60_000 }
  )
  // Created while the operator was on another step.
  const list = [project(2, 'made-while-away', AFTER), project(1, 'existing')]
  const { api } = mock('connected', () => list)
  const { view } = renderStep(client)
  await view.findByText('Waiting for a new project…')
  await act(() => client.refetchQueries())
  expect(
    view.queryByRole('button', { name: 'Open made-while-away' })
  ).toBeNull()
  expect(view.getByText('Waiting for a new project…')).toBeTruthy()
  api.restore()
})

test('a project another operator creates meanwhile is offered, not credited, and the step keeps watching', async () => {
  let list = [project(1, 'existing')]
  const { api, patches } = mock('connected', () => list)
  const { view, client } = renderStep()
  await view.findByText('Waiting for a new project…')

  list = [project(2, 'someone-elses', AFTER), ...list]
  await act(() => client.refetchQueries())
  await view.findByRole('button', { name: 'Open someone-elses' })
  // Nothing is completed until the operator opens one.
  expect(patches).toEqual([])

  // A later project still appears beside it, so the agent's is reachable.
  list = [project(3, 'agents-app', AFTER), ...list]
  await act(() => client.refetchQueries())
  fireEvent.click(await view.findByRole('button', { name: 'Open agents-app' }))
  await view.findByText('Project page')
  expect(patches).toEqual([{ done: ['app'], completed: true }])
  api.restore()
})

test('opening a new project whose deployment failed leaves the app step open', async () => {
  let list = [project(1, 'existing')]
  const { api, patches } = mock('connected', () => list, { 2: [null] })
  const { view, client } = renderStep()
  await view.findByText('Waiting for a new project…')

  list = [project(2, 'broken-app', AFTER), ...list]
  await act(() => client.refetchQueries())
  fireEvent.click(await view.findByRole('button', { name: 'Open broken-app' }))
  await view.findByText('Project page')
  // The wizard closes, but nothing is live, so the step is not done.
  expect(patches).toEqual([{ completed: true }])
  api.restore()
})

test('a project live in one environment marks the step done, however many deployments failed since', async () => {
  let list = [project(1, 'existing')]
  // Its production deployment is live; a preview has none. How many
  // failures came after it does not matter: the environment says what is live.
  const { api, patches } = mock('connected', () => list, { 2: [null, 3] })
  const { view, client } = renderStep()
  await view.findByText('Waiting for a new project…')

  list = [project(2, 'retried-app', AFTER), ...list]
  await act(() => client.refetchQueries())
  fireEvent.click(await view.findByRole('button', { name: 'Open retried-app' }))
  await view.findByText('Project page')
  expect(patches).toEqual([{ done: ['app'], completed: true }])
  api.restore()
})

test('an older project redeployed onto the first page is not offered as new', async () => {
  let list = [project(1, 'existing')]
  const { api, patches } = mock('connected', () => list)
  const { view, client } = renderStep()
  await view.findByText('Waiting for a new project…')

  // Project 21 was on page two; a redeploy moves it to the top of the list.
  list = [project(21, 'old-app', '2026-10-01T00:00:00Z'), ...list]
  await act(() => client.refetchQueries())
  expect(view.queryByRole('button', { name: 'Open old-app' })).toBeNull()
  expect(view.getByText('Waiting for a new project…')).toBeTruthy()
  expect(patches).toEqual([])
  api.restore()
})

/** The sample's API: creating it, deploying it, and its environment. */
function sampleApi() {
  const state = {
    // The sample's deployment, as the tracker and the step read it.
    status: 'running' as 'running' | 'completed',
    // The environment's current deployment. The server sets it before the
    // proxy confirms the route, so it may run ahead of `status`.
    pointer: null as number | null,
    lookupFails: false,
    created: [] as unknown[],
    deployed: [] as unknown[],
    // Holds the create request open until released, when set.
    hold: null as Promise<void> | null,
  }
  const sampleProject = { id: 5, name: 'hello-temps', slug: 'hello-temps' }
  const routes: Parameters<typeof mockApi>[0] = {
    'GET /nodes/capability': () =>
      jsonResponse({
        schedulable: true,
        can_manage_nodes: true,
        setup_path: '/settings/nodes',
      }),
    'POST /projects': async (request) => {
      state.created.push(await request.json())
      if (state.hold) await state.hold
      return jsonResponse(sampleProject)
    },
    'GET /projects/5/environments': () =>
      jsonResponse([
        {
          id: 7,
          project_id: 5,
          name: 'production',
          slug: 'production',
          is_preview: false,
          current_deployment_id: state.pointer,
        },
      ]),
    'POST /projects/5/environments/7/deploy/image': async (request) => {
      state.deployed.push(await request.json())
      return jsonResponse({ id: 9 })
    },
    'GET /projects/by-slug/hello-temps': () =>
      state.lookupFails
        ? jsonResponse(
            { title: 'Unavailable', detail: 'Database is down' },
            503
          )
        : jsonResponse(sampleProject),
    // What the tracker and the step follow.
    'GET /projects/5/last-deployment': () =>
      jsonResponse({
        deployment: {
          id: 9,
          project_id: 5,
          environment_id: 7,
          status: state.status,
          is_current: state.status === 'completed',
          created_at: 1_700_000_000_000,
          url: 'hello-temps-9.example.test',
          environment: {
            id: 7,
            name: 'production',
            slug: 'production',
            domains: ['hello-temps-production.example.test'],
          },
        },
      }),
  }
  return { state, routes }
}

test('without an agent, the sample leads, is followed in place, and the step is done once it is live', async () => {
  const sample = sampleApi()
  const { api, patches } = mock('missing', () => [], {}, sample.routes)
  let continued = 0
  const { view, client } = renderStep(undefined, () => continued++)

  await view.findByText(/No agent is connected yet/)
  expect(view.getAllByRole('radio')).toHaveLength(3)
  expect(
    view
      .getByRole('radio', { name: /A sample app/ })
      .getAttribute('aria-checked')
  ).toBe('true')
  fireEvent.click(
    await view.findByRole('button', { name: /Deploy sample app/ })
  )

  // Deployed from the wizard, which stays open to follow it.
  await view.findByText('Continue opens once the sample is live.')
  expect(sample.state.created).toHaveLength(1)
  expect(sample.state.deployed).toEqual([
    { image_ref: 'nginxinc/nginx-unprivileged:alpine' },
  ])
  // The sample is in the URL, so a reload keeps following it.
  expect(view.getByRole('status', { name: 'Search' }).textContent).toBe(
    '?sample=hello-temps'
  )
  const next = view.getByRole('button', { name: 'Continue' })
  expect(next.getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(next)
  expect(patches).toEqual([])
  expect(continued).toBe(0)

  // The environment already points at it while the proxy confirms the
  // route, which can still time out and be set back: not live yet.
  sample.state.pointer = 9
  await act(() => client.refetchQueries())
  // Give a wrong answer the time to render.
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)))
  expect(view.queryByText('The sample is live.')).toBeNull()
  expect(view.getByText('Continue opens once the sample is live.')).toBeTruthy()
  expect(
    view.getByRole('button', { name: 'Continue' }).getAttribute('aria-disabled')
  ).toBe('true')

  sample.state.status = 'completed'
  await act(() => client.refetchQueries())
  await view.findByText('The sample is live.')
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))
  await waitFor(() => expect(continued).toBe(1))
  // Done, and the wizard goes on: setup is not finished by the first step.
  expect(patches).toEqual([{ done: ['app'] }])
  api.restore()
})

test('picking another choice while the sample is being created does not offer a second one', async () => {
  const sample = sampleApi()
  let release: () => void = () => {}
  sample.state.hold = new Promise<void>((resolve) => {
    release = resolve
  })
  const { api } = mock('missing', () => [], {}, sample.routes)
  const { view } = renderStep()

  fireEvent.click(
    await view.findByRole('button', { name: /Deploy sample app/ })
  )
  await waitFor(() => expect(sample.state.created).toHaveLength(1))
  fireEvent.click(view.getByRole('radio', { name: /A new project/ }))
  fireEvent.click(view.getByRole('radio', { name: /A sample app/ }))
  // Still the same request, not a fresh card with an idle button.
  expect(view.queryByRole('button', { name: /Deploy sample app/ })).toBeNull()

  await act(async () => release())
  await view.findByText('Continue opens once the sample is live.')
  expect(sample.state.created).toHaveLength(1)
  expect(sample.state.deployed).toHaveLength(1)
  api.restore()
})

test('leaving the step while the sample is being created stays where the user went', async () => {
  const sample = sampleApi()
  let release: () => void = () => {}
  sample.state.hold = new Promise<void>((resolve) => {
    release = resolve
  })
  const { api } = mock('missing', () => [], {}, sample.routes)
  const { view } = renderStep()

  fireEvent.click(
    await view.findByRole('button', { name: /Deploy sample app/ })
  )
  await waitFor(() => expect(sample.state.created).toHaveLength(1))
  fireEvent.click(view.getByRole('radio', { name: /A new project/ }))
  fireEvent.click(view.getByRole('button', { name: 'Go to New project' }))
  await view.findByText('New project page')

  // The late result neither brings the step back nor follows the sample.
  await act(async () => release())
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)))
  expect(view.getByText('New project page')).toBeTruthy()
  expect(view.queryByText('What should go live first?')).toBeNull()
  api.restore()
})

test('after a reload, the sample in the URL is followed again, not deployed again', async () => {
  const sample = sampleApi()
  sample.state.status = 'completed'
  sample.state.pointer = 9
  const { api, patches } = mock('connected', () => [], {}, sample.routes)
  let continued = 0
  const { view } = renderStep(
    undefined,
    () => continued++,
    '/welcome?sample=hello-temps'
  )

  // The sample leads even with an agent connected: it is what was started.
  await view.findByText('The sample is live.')
  expect(
    view
      .getByRole('radio', { name: /A sample app/ })
      .getAttribute('aria-checked')
  ).toBe('true')
  expect(view.queryByRole('button', { name: /Deploy sample app/ })).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Continue' }))
  await waitFor(() => expect(continued).toBe(1))
  expect(patches).toEqual([{ done: ['app'] }])
  expect(sample.state.created).toEqual([])
  api.restore()
})

test('a failed liveness check says so and can be retried, instead of looking like waiting', async () => {
  const sample = sampleApi()
  sample.state.lookupFails = true
  const { api } = mock('missing', () => [], {}, sample.routes)
  const { view } = renderStep(
    undefined,
    () => {},
    '/welcome?sample=hello-temps'
  )

  await view.findByText('Database is down')
  expect(view.queryByText('Continue opens once the sample is live.')).toBeNull()
  expect(
    view.getByRole('button', { name: 'Continue' }).getAttribute('aria-disabled')
  ).toBe('true')

  sample.state.lookupFails = false
  sample.state.status = 'completed'
  fireEvent.click(view.getByRole('button', { name: 'Check again' }))
  await view.findByText('The sample is live.')
  expect(view.queryByRole('button', { name: 'Check again' })).toBeNull()
  api.restore()
})

test('New project goes to its page and leaves the step open', async () => {
  const { api, patches } = mock('missing', () => [])
  const { view } = renderStep()

  fireEvent.click(await view.findByRole('radio', { name: /A new project/ }))
  fireEvent.click(view.getByRole('button', { name: 'Go to New project' }))
  await view.findByText('New project page')
  // The wizard closes, but nothing is live yet, so the step stays open.
  expect(patches).toEqual([{ completed: true }])
  api.restore()
})

test('Do this later keeps the reason and goes on to the next step', async () => {
  const { api, patches } = mock('missing', () => [])
  let continued = 0
  const { view } = renderStep(undefined, () => continued++)

  fireEvent.click(await view.findByRole('button', { name: 'Do this later' }))
  await waitFor(() => expect(continued).toBe(1))
  expect(patches).toEqual([
    { later: [{ step: 'app', reason: 'Nothing deployed yet' }] },
  ])
  api.restore()
})
