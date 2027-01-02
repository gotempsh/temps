// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { client as apiClient } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import { getEnvironmentsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { MonitorConfig, ProjectResponse } from '@/api/client'
import {
  ProjectEnvironmentContext,
  type ProjectEnvironmentContextValue,
} from '@/components/project-frame/project-environment-context'
import CronMonitors from './CronMonitors'
import { CronJobs, MovedToCheckIns } from './CronJobs'

installBrowserWindow()
const original = apiClient.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(original)
})

test('cron limits validate before transport; a native API error preserves inputs for retry', async () => {
  const requests: Record<string, unknown>[] = []
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request =
          input instanceof Request ? input : new Request(input, init)
        if (request.method === 'POST') {
          requests.push(await request.json())
          return Response.json(
            {
              title: 'Service Unavailable',
              status: 503,
              detail: 'Synthetic monitor storage unavailable',
            },
            { status: 503 }
          )
        }
        return Response.json([])
      },
      { preconnect: fetch.preconnect }
    ),
  })
  const query = new QueryClient({
    defaultOptions: {
      queries: { retry: false, staleTime: Infinity },
      mutations: { retry: false },
    },
  })
  query.setQueryData(
    getEnvironmentsOptions({ path: { project_id: 17 } }).queryKey,
    []
  )
  const project = {
    id: 17,
    slug: 'synthetic',
    name: 'Synthetic',
  } as ProjectResponse
  const view = render(
    <QueryClientProvider client={query}>
      <MemoryRouter initialEntries={['/new']}>
        <CronMonitors project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const form = view.getByLabelText('Monitor slug').closest('form')!
  fireEvent.change(view.getByLabelText('Monitor slug'), {
    target: { value: 'synthetic-job' },
  })
  fireEvent.change(view.getByLabelText('Failures before alert'), {
    target: { value: '101' },
  })
  await act(async () => {
    fireEvent.submit(form)
  })
  expect(requests.length).toBe(0)
  expect(view.container.textContent).toContain(
    'Enter a whole number from 1 to 100.'
  )
  fireEvent.change(view.getByLabelText('Failures before alert'), {
    target: { value: '2' },
  })
  await act(async () => {
    fireEvent.submit(form)
  })
  await waitFor(() =>
    expect(view.container.textContent).toContain(
      'Synthetic monitor storage unavailable'
    )
  )
  expect(requests.length).toBe(1)
  expect(requests[0]).toEqual({
    slug: 'synthetic-job',
    environment_id: null,
    config: {
      schedule: { type: 'crontab', value: '0 * * * *' },
      timezone: 'UTC',
      checkin_margin: 1,
      max_runtime: 30,
      failure_issue_threshold: 2,
      recovery_threshold: 1,
      severity: 'warning',
    },
  })
  expect((view.getByLabelText('Monitor slug') as HTMLInputElement).value).toBe(
    'synthetic-job'
  )
  await act(async () => {
    fireEvent.submit(form)
  })
  await waitFor(() => expect(requests.length).toBe(2))
  query.clear()
})

/** Serves one existing monitor and records every create or update body,
 * and every requested URL when `urls` is given. An unconfigured one is what
 * a check-in without a schedule creates. With `configuredMeanwhile`, a
 * check-in configures it with that once it was read: a write expecting it
 * unconfigured is refused, as the server does. */
function serveMonitorWrites(
  bodies: Record<string, unknown>[],
  urls?: URL[],
  {
    configured = true,
    configuredMeanwhile,
  }: { configured?: boolean; configuredMeanwhile?: MonitorConfig } = {}
) {
  let reads = 0
  const monitor = {
    id: 4,
    slug: 'nightly-export',
    status: 'ok',
    environment_id: null,
    last_check_in_at: null,
    next_expected_at: null,
    config: configured
      ? {
          schedule: { type: 'crontab', value: '0 * * * *' },
          timezone: 'UTC',
          checkin_margin: 1,
          max_runtime: 30,
          failure_issue_threshold: 1,
          recovery_threshold: 1,
          severity: 'critical',
        }
      : null,
  }
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request =
          input instanceof Request ? input : new Request(input, init)
        urls?.push(new URL(request.url))
        const path = new URL(request.url).pathname.replace(/^\/api/, '')
        if (request.method === 'POST' || request.method === 'PATCH') {
          const body = (await request.json()) as Record<string, unknown>
          bodies.push(body)
          if (configuredMeanwhile && body.expect_unconfigured)
            return Response.json(
              {
                title: 'Cron monitor operation failed',
                status: 409,
                detail: 'Cron monitor 4 was configured since it was read',
              },
              { status: 409 }
            )
          return Response.json({ ...monitor, ...body })
        }
        if (path === '/projects/17/cron-monitors/4') {
          reads += 1
          return Response.json(
            configuredMeanwhile && reads > 1
              ? { ...monitor, config: configuredMeanwhile }
              : monitor
          )
        }
        if (path === '/projects/17/cron-monitors/4/runs')
          return Response.json({ items: [], total: 0, page: 1, page_size: 20 })
        return Response.json([])
      },
      { preconnect: fetch.preconnect }
    ),
  })
}

function renderCronForm(url: string) {
  const query = new QueryClient({
    defaultOptions: {
      queries: { retry: false, staleTime: Infinity },
      mutations: { retry: false },
    },
  })
  query.setQueryData(
    getEnvironmentsOptions({ path: { project_id: 17 } }).queryKey,
    []
  )
  const project = {
    id: 17,
    slug: 'synthetic',
    name: 'Synthetic',
  } as ProjectResponse
  return render(
    <QueryClientProvider client={query}>
      <MemoryRouter initialEntries={[url]}>
        <Routes>
          <Route
            path="/check-ins/*"
            element={<CronMonitors project={project} />}
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a severity chosen in the form is sent on create', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies)
  const view = renderCronForm('/check-ins/new')
  fireEvent.change(view.getByLabelText('Monitor slug'), {
    target: { value: 'synthetic-job' },
  })
  fireEvent.keyDown(view.getByLabelText('Alarm severity'), {
    key: 'ArrowDown',
  })
  fireEvent.click(await view.findByRole('option', { name: 'Critical' }))
  expect(view.getByLabelText('Alarm severity').textContent).toBe('Critical')
  await act(async () => {
    fireEvent.submit(view.getByLabelText('Monitor slug').closest('form')!)
  })
  await waitFor(() => expect(bodies.length).toBe(1))
  expect((bodies[0].config as Record<string, unknown>).severity).toBe(
    'critical'
  )
})

test('an edit that changes only the runtime sends only the runtime', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies)
  const view = renderCronForm('/check-ins/4/edit')
  const severity = await view.findByLabelText('Alarm severity')
  expect(severity.textContent).toBe('Critical')
  fireEvent.change(view.getByLabelText('Maximum runtime (minutes)'), {
    target: { value: '45' },
  })
  await act(async () => {
    fireEvent.submit(severity.closest('form')!)
  })
  await waitFor(() => expect(bodies.length).toBe(1))
  // A severity loaded earlier could undo a change made since in another tab.
  expect(bodies[0].config).toEqual({ max_runtime: 45 })
})

test('an edit that changes only the severity sends only the severity', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies)
  const view = renderCronForm('/check-ins/4/edit')
  const severity = await view.findByLabelText('Alarm severity')
  expect(severity.textContent).toBe('Critical')
  expect(view.container.textContent).toContain(
    'Raising it notifies again about an alarm that is already open. Lowering it applies from the next failure.'
  )
  fireEvent.keyDown(severity, { key: 'ArrowDown' })
  fireEvent.click(await view.findByRole('option', { name: 'Info' }))
  await act(async () => {
    fireEvent.submit(severity.closest('form')!)
  })
  await waitFor(() => expect(bodies.length).toBe(1))
  // The runtime and schedule this tab loaded may be stale: a newer value
  // saved elsewhere is kept, and the monitor's health is not reset.
  expect(bodies[0].config).toEqual({ severity: 'info' })
})

test('an edit that changes the schedule sends the whole schedule', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies)
  const view = renderCronForm('/check-ins/4/edit')
  const severity = await view.findByLabelText('Alarm severity')
  fireEvent.change(view.getByLabelText('Crontab expression'), {
    target: { value: '15 3 * * *' },
  })
  await act(async () => {
    fireEvent.submit(severity.closest('form')!)
  })
  await waitFor(() => expect(bodies.length).toBe(1))
  expect(bodies[0].config).toEqual({
    schedule: { type: 'crontab', value: '15 3 * * *' },
  })
})

// The server has nothing to merge a partial configuration into: without the
// schedule the form shows, it refuses the save.
for (const severity of [undefined, 'Critical']) {
  test(`the first configuration of a monitor sends everything shown (${severity ? 'severity changed' : 'unchanged'})`, async () => {
    const bodies: Record<string, unknown>[] = []
    serveMonitorWrites(bodies, undefined, { configured: false })
    const view = renderCronForm('/check-ins/4/edit')
    const field = await view.findByLabelText('Alarm severity')
    if (severity) {
      fireEvent.keyDown(field, { key: 'ArrowDown' })
      fireEvent.click(await view.findByRole('option', { name: severity }))
    }
    await act(async () => {
      fireEvent.submit(field.closest('form')!)
    })
    await waitFor(() => expect(bodies.length).toBe(1))
    expect(bodies[0].config).toEqual({
      schedule: { type: 'crontab', value: '0 * * * *' },
      timezone: 'UTC',
      checkin_margin: 1,
      max_runtime: 30,
      failure_issue_threshold: 1,
      recovery_threshold: 1,
      severity: severity?.toLowerCase() ?? 'warning',
    })
    expect(bodies[0].expect_unconfigured).toBe(true)
  })
}

test('a first configuration does not replace one a check-in saved meanwhile', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies, undefined, {
    configured: false,
    configuredMeanwhile: {
      schedule: { type: 'interval', value: 6, unit: 'hour' },
      timezone: 'UTC',
      checkin_margin: 5,
      max_runtime: 30,
      failure_issue_threshold: 1,
      recovery_threshold: 1,
      severity: 'critical',
    },
  })
  const view = renderCronForm('/check-ins/4/edit')
  const severity = await view.findByLabelText('Alarm severity')
  fireEvent.change(view.getByLabelText('Crontab expression'), {
    target: { value: '15 3 * * *' },
  })
  fireEvent.change(view.getByLabelText('Maximum runtime (minutes)'), {
    target: { value: '45' },
  })
  const form = severity.closest('form')!
  await act(async () => {
    fireEvent.submit(form)
  })
  await view.findByText('This monitor was configured while you were editing')
  expect(bodies.length).toBe(1)
  // What the check-in set is shown, and the edits made here are kept.
  const value = (label: string) =>
    (view.getByLabelText(label) as HTMLInputElement).value
  expect(view.getByLabelText('Alarm severity').textContent).toBe('Critical')
  expect(value('Crontab expression')).toBe('15 3 * * *')
  expect(value('Maximum runtime (minutes)')).toBe('45')

  await act(async () => {
    fireEvent.submit(form)
  })
  await waitFor(() => expect(bodies.length).toBe(2))
  expect(bodies[1]).toEqual({
    config: {
      schedule: { type: 'crontab', value: '15 3 * * *' },
      max_runtime: 45,
    },
  })
})

async function choose(
  view: ReturnType<typeof renderCronForm>,
  field: string,
  option: string
) {
  fireEvent.keyDown(view.getByLabelText(field), { key: 'ArrowDown' })
  fireEvent.click(await view.findByRole('option', { name: option }))
}

/** Tries an interval, then returns to the crontab the form was loaded with. */
async function toggleSchedule(view: ReturnType<typeof renderCronForm>) {
  await choose(view, 'Schedule type', 'Interval')
  fireEvent.change(view.getByLabelText('Interval'), { target: { value: '3' } })
  await choose(view, 'Schedule type', 'Crontab')
}

test('a schedule tried and undone is not an edit when a check-in configured the monitor meanwhile', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies, undefined, {
    configured: false,
    configuredMeanwhile: {
      schedule: { type: 'crontab', value: '0 0 * * *' },
      timezone: 'UTC',
      checkin_margin: 1,
      max_runtime: 30,
      failure_issue_threshold: 1,
      recovery_threshold: 1,
    },
  })
  const view = renderCronForm('/check-ins/4/edit')
  const form = (await view.findByLabelText('Alarm severity')).closest('form')!
  await toggleSchedule(view)
  await choose(view, 'Alarm severity', 'Critical')
  await act(async () => {
    fireEvent.submit(form)
  })
  await view.findByText('This monitor was configured while you were editing')
  expect(
    (view.getByLabelText('Crontab expression') as HTMLInputElement).value
  ).toBe('0 0 * * *')
  expect(view.getByLabelText('Alarm severity').textContent).toBe('Critical')

  await act(async () => {
    fireEvent.submit(form)
  })
  await waitFor(() => expect(bodies.length).toBe(2))
  expect(bodies[1]).toEqual({ config: { severity: 'critical' } })
})

test('a schedule tried and undone is not sent with an edit', async () => {
  const bodies: Record<string, unknown>[] = []
  serveMonitorWrites(bodies)
  const view = renderCronForm('/check-ins/4/edit')
  const form = (await view.findByLabelText('Alarm severity')).closest('form')!
  await toggleSchedule(view)
  await choose(view, 'Alarm severity', 'Info')
  await act(async () => {
    fireEvent.submit(form)
  })
  await waitFor(() => expect(bodies.length).toBe(1))
  expect(bodies[0]).toEqual({ config: { severity: 'info' } })
})

test('a monitor page checks notification delivery at the monitor severity', async () => {
  const urls: URL[] = []
  serveMonitorWrites([], urls)
  const view = renderCronForm('/check-ins/4')
  await view.findByLabelText('Check-in setup')
  await waitFor(() =>
    expect(
      urls.some((url) => url.pathname.endsWith('/notification-routes/coverage'))
    ).toBe(true)
  )
  const severities = urls
    .filter((url) => url.pathname.endsWith('/notification-routes/coverage'))
    .map((url) => url.searchParams.get('severity'))
  expect(severities).toEqual(['critical'])
})

/** Serves the cron pages' reads; records every path requested. */
function serveCronList(
  paths: string[],
  { jobs = true, monitors = false } = {}
) {
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const request =
          input instanceof Request ? input : new Request(input, init)
        const path = new URL(request.url).pathname.replace(/^\/api/, '')
        paths.push(path)
        const crons = path.match(/^\/projects\/17\/environments\/(\d+)\/crons$/)
        if (crons && !jobs) return Response.json([])
        if (crons)
          return Response.json([
            {
              id: 9,
              path: `/api/tick-${crons[1]}`,
              schedule: '*/10 * * * *',
              environment_id: Number(crons[1]),
              project_id: 17,
              created_at: '2026-01-01T00:00:00Z',
              next_run: null,
              mode: 'http',
              concurrency_policy: 'allow',
              retry_limit: 0,
            },
          ])
        if (path === '/projects/17/environments')
          return Response.json([
            { id: 3, name: 'production', slug: 'production' },
          ])
        if (path === '/projects/17/cron-monitors')
          return Response.json(
            monitors
              ? {
                  items: [
                    {
                      id: 4,
                      slug: 'nightly-export',
                      status: 'ok',
                      environment_id: null,
                      config: null,
                      last_check_in_at: null,
                      next_expected_at: null,
                    },
                  ],
                  total: 1,
                  page: 1,
                  page_size: 20,
                }
              : { items: [], total: 0, page: 1, page_size: 20 }
          )
        return Response.json({ configured: true })
      },
      { preconnect: fetch.preconnect }
    ),
  })
}

function CurrentLocation() {
  const location = useLocation()
  return (
    <output data-testid="location">
      {location.pathname + location.search}
    </output>
  )
}

/**
 * Renders the project's cron routes, as ProjectDetail registers them for a
 * hosted service, at `url` under a project bar set to `environment`.
 */
function renderCronRoutes(
  url: string,
  environment: { id: number; name: string; slug: string } | undefined,
  barState: { isError?: boolean; retry?: () => void } = {}
) {
  const query = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const project = {
    id: 17,
    slug: 'synthetic',
    name: 'Synthetic',
  } as ProjectResponse
  const bar = {
    environments: environment ? [environment] : [],
    isPending: false,
    isError: false,
    retry: () => {},
    ...barState,
    selection: { environment, all: false, source: 'url' },
  } as unknown as ProjectEnvironmentContextValue
  return render(
    <QueryClientProvider client={query}>
      <MemoryRouter initialEntries={[url]}>
        <ProjectEnvironmentContext.Provider value={bar}>
          <Routes>
            <Route path="/projects/synthetic">
              <Route
                path="cron-jobs"
                element={<CronJobs project={project} />}
              />
              <Route
                path="cron-jobs/*"
                element={<MovedToCheckIns project={project} />}
              />
              <Route
                path="check-ins/*"
                element={<CronMonitors project={project} />}
              />
            </Route>
          </Routes>
          <CurrentLocation />
        </ProjectEnvironmentContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const production = { id: 3, name: 'production', slug: 'production' }

test('Cron jobs lists the .temps.yaml jobs Temps runs, and nothing about check-ins but a pointer', async () => {
  const paths: string[] = []
  serveCronList(paths)
  const view = renderCronRoutes('/projects/synthetic/cron-jobs', production)

  const job = await view.findByRole('link', { name: /\/api\/tick-3/ })
  expect(job.getAttribute('href')).toBe(
    '/projects/synthetic/settings/cron-jobs/3/9'
  )
  expect(view.getByRole('button', { name: /How to add a job/ })).toBeTruthy()
  expect(view.queryByRole('link', { name: 'Create monitor' })).toBeNull()
  expect(
    view.getByRole('link', { name: 'Set up a check-in' }).getAttribute('href')
  ).toBe('/projects/synthetic/check-ins')
  expect(paths).not.toContain('/projects/17/cron-monitors')
})

test('the jobs follow the environment chosen in the project bar', async () => {
  const paths: string[] = []
  serveCronList(paths)
  const view = renderCronRoutes('/projects/synthetic/cron-jobs', {
    id: 5,
    name: 'staging',
    slug: 'staging',
  })

  await view.findByRole('link', { name: /\/api\/tick-5/ })
  expect(paths).toContain('/projects/17/environments/5/crons')
  expect(paths).not.toContain('/projects/17/environments/3/crons')
  // The bar picks the environment; the page has no picker of its own.
  expect(view.queryByLabelText('Environment')).toBeNull()
})

test('a failed environments read is reported with a retry, not as "no environments"', () => {
  serveCronList([])
  let retries = 0
  const view = renderCronRoutes('/projects/synthetic/cron-jobs', undefined, {
    isError: true,
    retry: () => retries++,
  })

  expect(view.getByText('Could not load environments')).toBeTruthy()
  expect(view.queryByRole('heading', { name: 'No cron jobs yet' })).toBeNull()
  fireEvent.click(view.getByRole('button', { name: 'Retry' }))
  expect(retries).toBe(1)
})

test('with no jobs, Cron jobs is the .temps.yaml guide itself', async () => {
  serveCronList([], { jobs: false })
  const view = renderCronRoutes('/projects/synthetic/cron-jobs', production)

  expect(
    await view.findByRole('heading', { name: 'No cron jobs in production' })
  ).toBeTruthy()
  // The snippet is on the page, not behind a button.
  expect(view.getByText(/at your repository root/)).toBeTruthy()
  expect(view.queryByRole('button', { name: /How to add a job/ })).toBeNull()
  expect(view.queryByRole('dialog')).toBeNull()
  expect(view.queryByRole('link', { name: 'Create monitor' })).toBeNull()
})

test('with no monitors, Check-ins offers one Create monitor and the SDK guide', async () => {
  const paths: string[] = []
  serveCronList(paths)
  const view = renderCronRoutes('/projects/synthetic/check-ins', production)

  expect(
    await view.findByRole('heading', { name: 'No check-in monitors yet' })
  ).toBeTruthy()
  expect(
    view
      .getAllByRole('link', { name: 'Create monitor' })
      .map((link) => link.getAttribute('href'))
  ).toEqual(['/projects/synthetic/check-ins/new'])
  expect(view.getByText('Send check-ins from your job')).toBeTruthy()
  expect(view.queryByRole('button', { name: /Refresh/ })).toBeNull()
  // The jobs Temps runs are another page.
  expect(paths.some((path) => path.endsWith('/crons'))).toBe(false)
})

test('Check-ins lists the monitors, with Refresh and Create monitor in the header', async () => {
  serveCronList([], { monitors: true })
  const view = renderCronRoutes('/projects/synthetic/check-ins', production)

  const monitor = await view.findByRole('link', { name: 'nightly-export' })
  expect(monitor.getAttribute('href')).toBe('/projects/synthetic/check-ins/4')
  expect(view.getByRole('button', { name: /Refresh/ })).toBeTruthy()
  expect(view.getAllByRole('link', { name: 'Create monitor' })).toHaveLength(1)
  expect(view.queryByText('Send check-ins from your job')).toBeNull()
})

test('an old monitor link under cron-jobs opens the same page under check-ins', async () => {
  serveCronList([])
  const view = renderCronRoutes(
    '/projects/synthetic/cron-jobs/4/edit?from=alarm',
    production
  )

  await waitFor(() =>
    expect(view.getByTestId('location').textContent).toBe(
      '/projects/synthetic/check-ins/4/edit?from=alarm'
    )
  )
})
