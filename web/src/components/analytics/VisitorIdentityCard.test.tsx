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
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { getAnalyticsIdentitySettingsOptions } from '@/api/client/@tanstack/react-query.gen'
import { ObservabilitySetupGuide } from '@/components/observability/ObservabilitySetupGuide'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { VisitorIdentityCard } from './VisitorIdentityCard'

installBrowserWindow()
afterEach(cleanup)

/** The guide renders highlighted code; give a loaded machine time. */
const WAIT = { timeout: 10_000 }
const TEST_TIMEOUT = 30_000

const project = { id: 17, name: 'Demo', slug: 'demo' } as ProjectResponse
type Mode = 'cookieless' | 'persistent'

function settings(mode: Mode) {
  return {
    accept_browser_identify: true,
    limitations: [],
    mode,
    project_id: 17,
    updated_at: '2026-01-01T00:00:00Z',
  }
}

/**
 * The identity card and the empty analytics guide on one query client.
 * Identity reads answer `initial` until `server.readsFail` is set (a save
 * sets it); a save answers with the mode it was sent.
 */
function mount(initial: Mode) {
  const server = { readsFail: false }
  const api = mockApi({
    'GET /projects/17': () => jsonResponse(project),
    'GET /projects/17/analytics/identity': () =>
      server.readsFail
        ? jsonResponse({ title: 'Identity read failed' }, 500)
        : jsonResponse(settings(initial)),
    'PUT /projects/17/analytics/identity': async (request) => {
      server.readsFail = true
      const body = (await request.json()) as { mode: Mode }
      return jsonResponse(settings(body.mode))
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <VisitorIdentityCard project={project} />
        <ObservabilitySetupGuide kind="analytics" projectId={17} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { api, client, view, server }
}

/** The guide's React snippet, as rendered. */
const COOKIELESS_TAG = 'ingestKey="<ingest-key>" cookieless>'
const PERSISTENT_TAG = 'ingestKey="<ingest-key>">'

type GuideState = Mode | 'error' | 'loading'

function guideState(text: string | null): GuideState {
  if (text?.includes(COOKIELESS_TAG)) return 'cookieless'
  if (text?.includes(PERSISTENT_TAG)) return 'persistent'
  if (text?.includes("Could not load the project's visitor identity")) {
    return 'error'
  }
  return 'loading'
}

const MODE_LABEL: Record<Mode, RegExp> = {
  cookieless: /Cookieless/,
  persistent: /Recognise returning visitors/,
}

async function saveMode(view: ReturnType<typeof render>, to: Mode) {
  fireEvent.click(view.getByRole('radio', { name: MODE_LABEL[to] }))
  const save = view.getByRole('button', { name: 'Save identity mode' })
  await waitFor(() => expect(save.hasAttribute('disabled')).toBe(false), WAIT)
  await act(async () => {
    fireEvent.click(save)
  })
}

// The save answers with the new mode and every read after it fails: the
// guide shows the saved mode, never the one the project left.
for (const [from, to] of [
  ['cookieless', 'persistent'],
  ['persistent', 'cookieless'],
] as const) {
  test(
    `after switching ${from} to ${to}, the guide shows ${to}, not ${from}`,
    async () => {
      const { api, view } = mount(from)
      try {
        await waitFor(
          () => expect(guideState(view.container.textContent)).toBe(from),
          WAIT
        )
        await saveMode(view, to)
        expect(api.called('PUT', '/projects/17/analytics/identity')).toBe(true)
        await waitFor(
          () => expect(guideState(view.container.textContent)).toBe(to),
          WAIT
        )
      } finally {
        api.restore()
      }
    },
    TEST_TIMEOUT
  )
}

// The mode changed elsewhere and the refresh fails: the cached mode may be
// the one the project left, so the guide says the read failed, with a
// Retry, instead of showing it.
test(
  'a failed refresh shows the error with a Retry, not the cached mode',
  async () => {
    const { api, client, view, server } = mount('cookieless')
    try {
      await waitFor(
        () => expect(guideState(view.container.textContent)).toBe('cookieless'),
        WAIT
      )
      server.readsFail = true
      await act(async () => {
        await client.invalidateQueries({
          queryKey: getAnalyticsIdentitySettingsOptions({
            path: { project_id: 17 },
          }).queryKey,
        })
      })
      await waitFor(
        () => expect(guideState(view.container.textContent)).toBe('error'),
        WAIT
      )
      expect(view.getByRole('button', { name: 'Retry' })).not.toBeNull()
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)

// A read started before the save answers after it, with the mode the
// project left: the saved mode stays.
test(
  'a read in flight during a save does not bring back the old mode',
  async () => {
    let reads = 0
    let answerLateRead: (response: Response) => void = () => {}
    const api = mockApi({
      'GET /projects/17': () => jsonResponse(project),
      'GET /projects/17/analytics/identity': () => {
        reads += 1
        if (reads === 1) return jsonResponse(settings('persistent'))
        return new Promise<Response>((resolve) => {
          answerLateRead = resolve
        })
      },
      'PUT /projects/17/analytics/identity': async (request) => {
        const body = (await request.json()) as { mode: Mode }
        return jsonResponse(settings(body.mode))
      },
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const queryKey = getAnalyticsIdentitySettingsOptions({
      path: { project_id: 17 },
    }).queryKey
    const view = render(
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <VisitorIdentityCard project={project} />
          <ObservabilitySetupGuide kind="analytics" projectId={17} />
        </MemoryRouter>
      </QueryClientProvider>
    )
    try {
      await waitFor(
        () => expect(guideState(view.container.textContent)).toBe('persistent'),
        WAIT
      )
      await act(async () => {
        void client.invalidateQueries({ queryKey })
      })
      await waitFor(() => expect(reads).toBe(2), WAIT)
      await saveMode(view, 'cookieless')
      await waitFor(
        () =>
          expect(api.called('PUT', '/projects/17/analytics/identity')).toBe(
            true
          ),
        WAIT
      )
      await waitFor(
        () =>
          expect(
            (client.getQueryData(queryKey) as { mode?: Mode } | undefined)?.mode
          ).toBe('cookieless'),
        WAIT
      )
      await act(async () => {
        answerLateRead(jsonResponse(settings('persistent')))
        await new Promise((resolve) => setTimeout(resolve, 100))
      })
      expect(
        (client.getQueryData(queryKey) as { mode?: Mode } | undefined)?.mode
      ).toBe('cookieless')
      await waitFor(
        () => expect(guideState(view.container.textContent)).toBe('cookieless'),
        WAIT
      )
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)

// The save marks the read out of date, so the next view reads the server
// again, without reading now: a read failing right after the save would
// replace the saved mode with an error.
test(
  'a save marks the identity read out of date without reading it again now',
  async () => {
    const { api, client, view } = mount('persistent')
    const queryKey = getAnalyticsIdentitySettingsOptions({
      path: { project_id: 17 },
    }).queryKey
    const identityReads = () =>
      api.calls.filter(
        (call) =>
          call.method === 'GET' &&
          call.path === '/projects/17/analytics/identity'
      ).length
    try {
      await waitFor(
        () => expect(guideState(view.container.textContent)).toBe('persistent'),
        WAIT
      )
      const readsBeforeSave = identityReads()
      await saveMode(view, 'cookieless')
      await waitFor(
        () => expect(client.getQueryState(queryKey)?.isInvalidated).toBe(true),
        WAIT
      )
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 100))
      })
      expect(identityReads()).toBe(readsBeforeSave)
      expect(guideState(view.container.textContent)).toBe('cookieless')
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)
