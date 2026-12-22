// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, mock, test } from 'bun:test'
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
import { COOKIELESS_SDK_VERSION } from '@/lib/cookieless-sdk'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'

// The globe pulls in three.js, which the test runner cannot load.
mock.module('@/components/analytics/EarthGlobe', () => ({
  EarthGlobe: () => null,
}))
const { ProjectAnalytics } = await import('./ProjectAnalytics')

installBrowserWindow()

/** The wizard renders highlighted code; give a loaded machine time. */
const WAIT = { timeout: 10_000 }
const TEST_TIMEOUT = 30_000
afterEach(cleanup)

const project = { id: 17, slug: 'demo', name: 'Demo' } as ProjectResponse

type IdentityAnswer = 'pending' | 'failed' | 'persistent' | 'cookieless'

/**
 * The analytics setup wizard on its install step, with the project's
 * identity read answering `identity`.
 */
async function installStep(identity: IdentityAnswer, framework?: RegExp) {
  const api = mockApi({
    'GET /projects/17/has-events': () => jsonResponse({ has_events: false }),
    'GET /projects/17/analytics/identity': () => {
      if (identity === 'pending') return new Promise<Response>(() => {})
      if (identity === 'failed') {
        return jsonResponse({ title: 'Identity read failed' }, 500)
      }
      return jsonResponse({
        accept_browser_identify: true,
        limitations: [],
        mode: identity,
        project_id: 17,
        updated_at: '2026-01-01T00:00:00Z',
      })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/setup']}>
        <ProjectAnalytics project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  if (framework) {
    await act(async () => {
      fireEvent.click(view.getByRole('button', { name: framework }))
    })
  }
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /Continue/ }))
  })
  return { view, api }
}

test(
  'the install step waits for the identity mode instead of assuming one',
  async () => {
    const { view, api } = await installStep('pending')
    try {
      await waitFor(
        () =>
          expect(view.queryByTestId('identity-mode-loading')).not.toBeNull(),
        WAIT
      )
      const html = view.container.innerHTML
      expect(html).not.toContain('TempsAnalyticsProvider')
      expect(html).not.toContain('/temps add analytics')
      expect(
        view.queryByRole('button', { name: 'Hand off to agent' })
      ).toBeNull()
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)

test(
  'a failed identity read says so with a Retry, and hands out no setup',
  async () => {
    const { view, api } = await installStep('failed')
    try {
      await waitFor(
        () => expect(view.queryByTestId('identity-mode-failed')).not.toBeNull(),
        WAIT
      )
      expect(view.getByRole('button', { name: 'Retry' })).not.toBeNull()
      const html = view.container.innerHTML
      expect(html).not.toContain('TempsAnalyticsProvider')
      expect(html).not.toContain('/temps add analytics')
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)

test(
  'the skill command carries the project’s identity mode',
  async () => {
    const cookieless = await installStep('cookieless')
    try {
      await waitFor(
        () =>
          expect(cookieless.view.container.innerHTML).toContain(
            '/temps add analytics with the cookieless prop on TempsAnalyticsProvider'
          ),
        WAIT
      )
      // The release npm tags latest ignores the option: the install is pinned.
      // Text, not markup: highlighting splits a command into spans.
      const text = cookieless.view.container.textContent ?? ''
      expect(text).toContain(
        `npm install @temps-sdk/react-analytics@${COOKIELESS_SDK_VERSION}`
      )
      expect(text).not.toMatch(/npm install @temps-sdk\/react-analytics(?!@)/)
    } finally {
      cookieless.api.restore()
      cleanup()
    }

    const persistent = await installStep('persistent')
    try {
      await waitFor(
        () =>
          expect(persistent.view.container.innerHTML).toContain(
            '/temps add analytics'
          ),
        WAIT
      )
      const html = persistent.view.container.innerHTML
      expect(html).not.toContain('with the cookieless prop')
      expect(html).not.toMatch(/TempsAnalyticsProvider[^&]*cookieless/)
      expect(persistent.view.container.textContent).toMatch(
        /npm install @temps-sdk\/react-analytics(?!@)/
      )
    } finally {
      persistent.api.restore()
    }
  },
  TEST_TIMEOUT
)

test(
  'the Remix setup of a cookieless project installs a release that takes the prop',
  async () => {
    const { view, api } = await installStep('cookieless', /Remix/)
    try {
      await waitFor(
        () => expect(view.container.textContent).toContain('app/root.tsx'),
        WAIT
      )
      const text = view.container.textContent ?? ''
      expect(text).toContain('1. Install the SDK')
      expect(text).toContain(
        `npm install @temps-sdk/react-analytics@${COOKIELESS_SDK_VERSION}`
      )
      expect(text).toContain('2. Wrap your app with the provider')
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)

test(
  'the setup of a project hosted elsewhere stays up instead of reloading the identity mode in a loop',
  async () => {
    const api = mockApi({
      'GET /projects/17/has-events': () => jsonResponse({ has_events: false }),
      'GET /projects/17/analytics/identity': () =>
        jsonResponse({
          accept_browser_identify: true,
          limitations: [],
          mode: 'persistent',
          project_id: 17,
          updated_at: '2026-01-01T00:00:00Z',
        }),
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={['/setup']}>
          <ProjectAnalytics
            project={{ ...project, hosting: 'external' } as ProjectResponse}
          />
        </MemoryRouter>
      </QueryClientProvider>
    )
    const identityReads = () =>
      api.calls.filter(
        (call) =>
          call.method === 'GET' &&
          call.path === '/projects/17/analytics/identity'
      ).length
    try {
      await act(async () => {
        fireEvent.click(view.getByRole('button', { name: /Continue/ }))
      })
      await waitFor(
        () => expect(view.queryByText('Analytics ingest key')).not.toBeNull(),
        WAIT
      )
      // The ingest key setup reads the mode too. Mounting under the gate
      // must not start a read that hides it again, over and over.
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 500))
      })
      expect(view.queryByTestId('identity-mode-loading')).toBeNull()
      expect(view.queryByText('Analytics ingest key')).not.toBeNull()
      expect(identityReads()).toBeLessThanOrEqual(2)
    } finally {
      api.restore()
    }
  },
  TEST_TIMEOUT
)
