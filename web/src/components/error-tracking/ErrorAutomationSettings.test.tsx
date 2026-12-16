// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { MemoryRouter } from 'react-router'

import type {
  AutoResolveResponse,
  DsnForwardingResponse,
  ErrorIssueTemplateResponse,
  PerformanceThresholdsResponse,
  ProjectDsnResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ErrorAutomationSettings } from './ErrorAutomationSettings'

installBrowserWindow()
afterEach(cleanup)

const AUTO_RESOLVE = '/projects/3/error-auto-resolve'
const TEMPLATE = '/projects/3/error-issue-template'
const THRESHOLDS = '/projects/3/performance-issues/thresholds'
const DSNS = '/projects/3/dsns'
const FORWARDING = '/projects/3/dsns/9/forwarding'

const autoResolve: AutoResolveResponse = {
  after_hours: null,
  min_hours: 1,
  max_hours: 720,
  preview_hours: null,
  would_resolve: 0,
}
const template: ErrorIssueTemplateResponse = {
  title_prefix: null,
  labels: [],
  body_footer: null,
  max_title_prefix_chars: 64,
  max_labels: 10,
  max_label_chars: 50,
  max_body_footer_chars: 2000,
}
const thresholds: PerformanceThresholdsResponse = {
  n_plus_one_min_repeats: 5,
  n_plus_one_min_total_ms: 50,
  default_min_repeats: 5,
  default_min_total_ms: 50,
  min_repeats: 2,
  max_repeats: 1000,
  max_total_ms: 60_000,
}
const dsn: ProjectDsnResponse = {
  id: 9,
  project_id: 3,
  name: 'Production',
  dsn: 'https://pub@temps.example.test/3',
  public_key: 'pub',
  is_active: true,
  event_count: 0,
  created_at: '2026-12-01T00:00:00Z',
}
const forwardingOff: DsnForwardingResponse = {
  dsn_id: 9,
  enabled: false,
  target: null,
  target_host: null,
  forwarded: 0,
  failed: 0,
  dropped: 0,
  last_success_at: null,
  last_error: null,
  last_error_at: null,
  stats_since: '2026-12-01T00:00:00Z',
  replay_forwarded: true,
}

function wrap(children: ReactNode) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter>{children}</MemoryRouter>
    </QueryClientProvider>
  )
}

function routes(
  extra: Record<string, (r: Request) => Response | Promise<Response>> = {}
) {
  return {
    [`GET ${AUTO_RESOLVE}`]: (r: Request) => {
      const hours = new URL(r.url).searchParams.get('preview_hours')
      return jsonResponse(
        hours
          ? { ...autoResolve, preview_hours: Number(hours), would_resolve: 4 }
          : autoResolve
      )
    },
    [`GET ${TEMPLATE}`]: () => jsonResponse(template),
    [`GET ${THRESHOLDS}`]: () => jsonResponse(thresholds),
    [`GET ${DSNS}`]: () => jsonResponse([dsn]),
    [`GET ${FORWARDING}`]: () => jsonResponse(forwardingOff),
    ...extra,
  }
}

test('turning auto-resolve on previews how many issues it would resolve, then saves the hours', async () => {
  let saved: unknown = null
  mockApi(
    routes({
      [`PUT ${AUTO_RESOLVE}`]: async (r) => {
        saved = await r.json()
        return jsonResponse({ ...autoResolve, after_hours: 168 })
      },
    })
  )
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  const toggle = await view.findByRole('switch', {
    name: 'Resolve quiet issues automatically',
  })
  fireEvent.click(toggle)
  await view.findByText('4 open issues would resolve now.', undefined, {
    timeout: 2000,
  })
  const form = toggle.closest('form') as HTMLFormElement
  fireEvent.submit(form)
  await waitFor(() => expect(saved).toEqual({ after_hours: 168 }))
})

test('the issue template sends labels as a list and clears empty fields', async () => {
  let saved: unknown = null
  mockApi(
    routes({
      [`PUT ${TEMPLATE}`]: async (r) => {
        saved = await r.json()
        return jsonResponse({ ...template, labels: ['bug', 'p1'] })
      },
    })
  )
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  const labels = await view.findByLabelText(/^Labels/)
  fireEvent.change(labels, { target: { value: 'bug, p1, bug' } })
  fireEvent.submit(labels.closest('form') as HTMLFormElement)
  await waitFor(() =>
    expect(saved).toEqual({
      title_prefix: null,
      labels: ['bug', 'p1'],
      body_footer: null,
    })
  )
})

test('N+1 thresholds outside the server range are refused before saving', async () => {
  const api = mockApi(routes())
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  const repeats = await view.findByLabelText(/^Repeated queries/)
  fireEvent.change(repeats, { target: { value: '1' } })
  fireEvent.submit(repeats.closest('form') as HTMLFormElement)
  await view.findByText('At least 2 repeated queries.')
  expect(api.called('PUT', THRESHOLDS)).toBe(false)
})

test('a DSN can forward to another tracker, and shows when it fails', async () => {
  let saved: unknown = null
  // The server answers reads with what was last saved.
  let stored: DsnForwardingResponse = forwardingOff
  mockApi(
    routes({
      [`GET ${FORWARDING}`]: () => jsonResponse(stored),
      [`PUT ${FORWARDING}`]: async (r) => {
        saved = await r.json()
        stored = {
          ...forwardingOff,
          enabled: true,
          target: 'https://***@errors.example.test/42',
          target_host: 'errors.example.test',
          failed: 2,
          last_error: 'HTTP 403',
          last_error_at: '2026-12-06T10:00:00Z',
        }
        return jsonResponse(stored)
      },
    })
  )
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  await view.findByText('Not forwarding')
  const input = view.getByLabelText('DSN to forward Production events to')
  fireEvent.change(input, {
    target: { value: 'https://abc123@errors.example.test/42' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Forward' }))
  await waitFor(() =>
    expect(saved).toEqual({
      forward_dsn: 'https://abc123@errors.example.test/42',
    })
  )
  await view.findByText(/Failing to reach errors.example.test: HTTP 403/)
  expect(view.getByText('https://***@errors.example.test/42')).toBeTruthy()
  expect(view.getByRole('button', { name: 'Stop' })).toBeTruthy()
})

const forwardingOn: DsnForwardingResponse = {
  ...forwardingOff,
  enabled: true,
  target: 'https://***@errors.example.test/42',
  target_host: 'errors.example.test',
  forwarded: 1204,
  last_success_at: '2026-12-06T10:00:00Z',
  stats_since: '2026-12-05T08:00:00Z',
}

test('a forwarding DSN always shows its counts, even with no failure', async () => {
  mockApi(routes({ [`GET ${FORWARDING}`]: () => jsonResponse(forwardingOn) }))
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  expect(
    await view.findByText(/1,204 forwarded · 0 failed · 0 dropped/)
  ).toBeTruthy()
  expect(view.getByText(/Counted since/)).toBeTruthy()
  expect(view.queryByText(/Session replays are not forwarded/)).toBeNull()
})

test('typing a new target says the counts start again', async () => {
  mockApi(routes({ [`GET ${FORWARDING}`]: () => jsonResponse(forwardingOn) }))
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  await view.findByText(/1,204 forwarded/)
  expect(
    view.queryByText('Replacing the target starts these counts again.')
  ).toBeNull()
  fireEvent.change(view.getByLabelText('DSN to forward Production events to'), {
    target: { value: 'https://def456@other.example.test/7' },
  })
  expect(
    await view.findByText('Replacing the target starts these counts again.')
  ).toBeTruthy()
})

test('Stop sends nothing until it is confirmed', async () => {
  let saved: unknown = null
  mockApi(
    routes({
      [`GET ${FORWARDING}`]: () => jsonResponse(forwardingOn),
      [`PUT ${FORWARDING}`]: async (r) => {
        saved = await r.json()
        return jsonResponse(forwardingOff)
      },
    })
  )
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  await view.findByText(/1,204 forwarded/)
  fireEvent.click(view.getByRole('button', { name: 'Stop' }))
  expect(await view.findByText('Stop forwarding?')).toBeTruthy()
  expect(
    view.getByText(
      'Events stop reaching errors.example.test. To resume, paste the DSN again.'
    )
  ).toBeTruthy()
  expect(saved).toBeNull()
  const dialog = view.getByRole('alertdialog')
  const confirm = [...dialog.querySelectorAll('button')].find(
    (button) => button.textContent === 'Stop'
  )
  fireEvent.click(confirm!)
  await waitFor(() => expect(saved).toEqual({ forward_dsn: null }))
})

test('a cookieless service says its replays are not forwarded', async () => {
  mockApi(
    routes({
      [`GET ${FORWARDING}`]: () =>
        jsonResponse({ ...forwardingOn, replay_forwarded: false }),
    })
  )
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  expect(
    await view.findByText(
      'Session replays are not forwarded: this service tracks visitors without cookies.'
    )
  ).toBeTruthy()
})

test('a saved auto-resolve stays on while the setting is read again', async () => {
  let putDone = false
  mockApi(
    routes({
      [`GET ${AUTO_RESOLVE}`]: (r) => {
        const hours = new URL(r.url).searchParams.get('preview_hours')
        if (hours) {
          return jsonResponse({
            ...autoResolve,
            preview_hours: Number(hours),
            would_resolve: 4,
          })
        }
        // The re-read after saving never answers: the form must show what
        // was saved, not jump back to the value read before.
        return putDone
          ? new Promise<Response>(() => {})
          : jsonResponse(autoResolve)
      },
      [`PUT ${AUTO_RESOLVE}`]: () => {
        putDone = true
        return jsonResponse({ ...autoResolve, after_hours: 168 })
      },
    })
  )
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))
  const toggle = await view.findByRole('switch', {
    name: 'Resolve quiet issues automatically',
  })
  fireEvent.click(toggle)
  fireEvent.submit(toggle.closest('form') as HTMLFormElement)
  await waitFor(() => expect(putDone).toBe(true))
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(
    view
      .getByRole('switch', { name: 'Resolve quiet issues automatically' })
      .getAttribute('aria-checked')
  ).toBe('true')
})

test('a saved template, thresholds or forwarding target is read again from the server', async () => {
  const api = mockApi(
    routes({
      [`PUT ${TEMPLATE}`]: () => jsonResponse(template),
      [`PUT ${THRESHOLDS}`]: () => jsonResponse(thresholds),
      [`PUT ${FORWARDING}`]: () => jsonResponse(forwardingOn),
    })
  )
  const reads = (path: string) =>
    api.calls.filter((c) => c.method === 'GET' && c.path === path).length
  const view = render(wrap(<ErrorAutomationSettings projectId={3} />))

  const labels = await view.findByLabelText(/^Labels/)
  const templateReads = reads(TEMPLATE)
  fireEvent.change(labels, { target: { value: 'bug' } })
  fireEvent.submit(labels.closest('form') as HTMLFormElement)
  await waitFor(() => expect(reads(TEMPLATE)).toBeGreaterThan(templateReads))

  const repeats = await view.findByLabelText(/^Repeated queries/)
  const thresholdReads = reads(THRESHOLDS)
  fireEvent.change(repeats, { target: { value: '7' } })
  fireEvent.submit(repeats.closest('form') as HTMLFormElement)
  await waitFor(() => expect(reads(THRESHOLDS)).toBeGreaterThan(thresholdReads))

  await view.findByText('Not forwarding')
  const target = view.getByLabelText('DSN to forward Production events to')
  const forwardingReads = reads(FORWARDING)
  fireEvent.change(target, {
    target: { value: 'https://key@errors.example.test/1' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Forward' }))
  await waitFor(() =>
    expect(reads(FORWARDING)).toBeGreaterThan(forwardingReads)
  )
})
