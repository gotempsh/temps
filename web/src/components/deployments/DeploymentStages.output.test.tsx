// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type {
  DeploymentJobResponse,
  DeploymentResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import {
  AiAssistantContext,
  type AiAssistantValue,
} from '@/components/ai/AiAssistantContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { installFakeLogPaneLayout } from '@/test/fake-log-pane-layout'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { DeploymentStages } from './DeploymentStages'

installBrowserWindow()
installFakeLogPaneLayout()
afterEach(cleanup)

const ASSISTANT: AiAssistantValue = {
  isOpen: false,
  projectId: null,
  openSeq: 0,
  open: () => {},
  openPage: () => {},
  clearInitialContext: () => {},
  close: () => {},
  toggle: () => {},
  pageContext: null,
  setPageContext: () => {},
  currentProject: null,
  setCurrentProject: () => {},
}

function job(id: number, name: string): DeploymentJobResponse {
  return {
    id,
    name,
    job_id: `job-${id}`,
    job_type: 'build',
    log_id: `log-${id}`,
    deployment_id: 7,
    status: 'success',
    execution_order: id,
    created_at: new Date(1).toISOString(),
    updated_at: new Date(1).toISOString(),
  } as DeploymentJobResponse
}

const WRITTEN = 1200

/** The log of `job-2`, as the server sends it: one JSON entry per line. */
const logBody = Array.from({ length: WRITTEN }, (_, index) =>
  JSON.stringify({
    level: index % 100 === 0 ? 'warning' : 'info',
    message: `step ${index + 1}`,
    timestamp: new Date(1).toISOString(),
    line: index + 1,
  })
).join('\n')

async function openLog() {
  const api = mockApi({
    'GET /projects/1/deployments/7/jobs': () =>
      jsonResponse({ jobs: [job(2, 'Build image')], total: 1 }),
    'GET /projects/1/deployments/7/jobs/job-2/logs': () =>
      new Response(logBody, { headers: { 'content-type': 'text/plain' } }),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <AiAssistantContext.Provider value={ASSISTANT}>
        <DeploymentStages
          project={{ id: 1, slug: 'demo', name: 'demo' } as ProjectResponse}
          deployment={{ id: 7 } as DeploymentResponse}
        />
      </AiAssistantContext.Provider>
    </QueryClientProvider>
  )
  fireEvent.click(
    await view.findByRole('button', { name: 'Show logs for Build image' })
  )
  const copy = (await view.findByRole('button', {
    name: 'Copy logs',
  })) as HTMLButtonElement
  await waitFor(() => expect(copy.disabled).toBe(false))
  return { api, view, copy }
}

test('Copy logs copies every line, drawn or not', async () => {
  const written: string[] = []
  const clipboard = Object.getOwnPropertyDescriptor(navigator, 'clipboard')
  Object.defineProperty(navigator, 'clipboard', {
    configurable: true,
    value: { writeText: async (text: string) => void written.push(text) },
  })
  const { api, view, copy } = await openLog()
  const drawn = view.container.querySelectorAll('[data-row-key]').length
  expect(drawn).toBeGreaterThan(0)
  expect(drawn).toBeLessThan(100)

  fireEvent.click(copy)
  await waitFor(() => expect(written).toHaveLength(1))
  const copied = written[0].split('\n')
  expect(copied).toHaveLength(WRITTEN)
  expect(copied[0]).toBe('[1970-01-01T00:00:00.001Z] [WARNING] step 1')
  expect(copied[WRITTEN - 1]).toBe(
    `[1970-01-01T00:00:00.001Z] [INFO] step ${WRITTEN}`
  )
  if (clipboard) Object.defineProperty(navigator, 'clipboard', clipboard)
  else Reflect.deleteProperty(navigator, 'clipboard')
  api.restore()
})

test('filters look through the whole log, not only the drawn lines', async () => {
  const { api, view } = await openLog()
  const shown = () =>
    [...view.container.querySelectorAll<HTMLElement>('[data-row-key]')].map(
      (row) => Number(row.dataset.rowKey)
    )
  const search = view.getByPlaceholderText('Search logs')
  fireEvent.change(search, { target: { value: 'STEP 77' } })
  await waitFor(() =>
    expect(shown()).toEqual([
      77, 770, 771, 772, 773, 774, 775, 776, 777, 778, 779,
    ])
  )
  fireEvent.change(search, { target: { value: 'nowhere' } })
  await view.findByText('No logs match the current filters')
  fireEvent.change(search, { target: { value: '' } })
  fireEvent.click(view.getByRole('button', { name: /Warning/ }))
  await waitFor(() =>
    expect(shown()).toEqual(
      Array.from({ length: 12 }, (_, index) => index * 100 + 1)
    )
  )
  api.restore()
})
