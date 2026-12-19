// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { cleanup, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import type { CronExecutionInfo, CronInfo, ProjectResponse } from '@/api/client'
import { client } from '@/api/client/client.gen'
import { installBrowserWindow } from '@/test/dom'
import { CronJobDetail } from './CronJobDetail'
import {
  RUNNING_EXECUTIONS_POLL_MS,
  executionsPollInterval,
} from './cronExecutionStatus'

installBrowserWindow()
const realFetch = globalThis.fetch
const realBaseUrl = client.getConfig().baseUrl
afterEach(() => {
  cleanup()
  globalThis.fetch = realFetch
  client.setConfig({ baseUrl: realBaseUrl })
})

const cron: CronInfo = {
  id: 3,
  project_id: 1,
  environment_id: 2,
  path: '/tasks/slow',
  schedule: '* * * * *',
  mode: 'http',
  concurrency_policy: 'forbid',
  retry_limit: 0,
  has_workflow_input: false,
  next_run: null,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}
const running: CronExecutionInfo = {
  id: 4,
  cron_id: 3,
  executed_at: '2026-01-02T00:00:00Z',
  headers: '{}',
  response_time_ms: 0,
  status_code: 0,
  state: 'running',
  url: 'https://example.test/tasks/slow',
}
const failed: CronExecutionInfo = {
  ...running,
  response_time_ms: 1_500,
  status_code: 503,
  state: 'failed',
  error_message: 'Service unavailable',
}

describe('CronJobDetail history polling', () => {
  test('polls only while a listed run is running', () => {
    expect(executionsPollInterval(undefined)).toBe(false)
    expect(executionsPollInterval([])).toBe(false)
    expect(executionsPollInterval([failed])).toBe(false)
    expect(executionsPollInterval([failed, running])).toBe(
      RUNNING_EXECUTIONS_POLL_MS
    )
  })

  test(
    'a running row reaches its final status and duration without a reload',
    async () => {
      let historyReads = 0
      client.setConfig({ baseUrl: 'http://console.example.test/api' })
      globalThis.fetch = (async (request: Request) => {
        const url = new URL(request.url)
        let body: unknown = cron
        if (url.pathname.endsWith('/executions')) {
          historyReads += 1
          body = [historyReads === 1 ? running : failed]
        }
        return new Response(JSON.stringify(body), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        })
      }) as unknown as typeof fetch
      const queryClient = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })

      const view = render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={['/environments/2/crons/3']}>
            <Routes>
              <Route
                path="/environments/:environmentId/crons/:cronId"
                element={
                  <CronJobDetail
                    project={{ id: 1, slug: 'sample' } as ProjectResponse}
                  />
                }
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>
      )

      await waitFor(() => expect(view.getByText('Running')).toBeTruthy())
      await waitFor(
        () => {
          expect(view.getByText('Failed')).toBeTruthy()
          expect(view.getByText('1.5s')).toBeTruthy()
          expect(view.getByText('Status: 503')).toBeTruthy()
        },
        { timeout: RUNNING_EXECUTIONS_POLL_MS * 2 }
      )
      expect(view.queryByText('Running')).toBeNull()

      // Nothing is running any more: the history is not read again.
      const reads = historyReads
      await new Promise((resolve) =>
        setTimeout(resolve, RUNNING_EXECUTIONS_POLL_MS + 500)
      )
      expect(historyReads).toBe(reads)
      queryClient.clear()
    },
    RUNNING_EXECUTIONS_POLL_MS * 4
  )
})
