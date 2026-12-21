// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { TelemetrySettings } from './TelemetrySettings'

installBrowserWindow()
afterEach(cleanup)

const SETTINGS = {
  project_id: 7,
  fidelity: 'queryable',
  attribute_allowlist: [],
  write_mode: 'local',
  effective_write_mode: 'local',
  analytics_write_mode: 'local',
  cloud_write_mode_available: false,
  reason: 'Cloud telemetry export is switched off',
  setup_path: '/settings/cloud',
  queued_spans: 0,
  dead_lettered_spans: 0,
  delivery_failing: false,
  retrying_spans: 0,
  delivery_gaps: [],
  delivery_gaps_truncated: false,
  gap_windows: [],
  intervals: [],
}

// With export off, lowering fidelity would strand queued analytics. The
// server refuses until the operator confirms; the console names the count,
// says the points are never delivered, and resends with the confirmation.
test('a downgrade that would discard queued analytics is confirmed, then resent', async () => {
  const bodies: Array<Record<string, unknown>> = []
  const api = mockApi({
    'GET /otel/cloud-telemetry/projects/7': () => jsonResponse(SETTINGS),
    'PATCH /otel/cloud-telemetry/projects/7': async (request) => {
      const body = (await request.json()) as Record<string, unknown>
      bodies.push(body)
      if (!body.discard_queued_metrics) {
        return jsonResponse(
          {
            title: 'Lowering Fidelity Would Discard Queued Analytics',
            detail: 'Project 7 cannot lower its fidelity without discarding.',
            status: 409,
            blocked_by: 'queued_metrics_discard',
            queued_metrics: 3,
            confirm_with: 'discard_queued_metrics',
          },
          409
        )
      }
      return jsonResponse({
        ...SETTINGS,
        fidelity: 'metered',
        discarded_queued_metrics: 3,
      })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const project = { id: 7, name: 'web', slug: 'web' } as ProjectResponse

  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <TelemetrySettings project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )

  const metered = await waitFor(() => {
    const radio = document.getElementById('fidelity-metered')
    expect(radio).not.toBeNull()
    return radio as HTMLElement
  })
  await act(async () => {
    fireEvent.click(metered)
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save changes' }))
  })

  const dialog = await waitFor(() => {
    const found = document.body.querySelector('[role="alertdialog"]')
    expect(found).not.toBeNull()
    return found as HTMLElement
  })
  expect(dialog.textContent).toContain('3 analytics points')
  expect(dialog.textContent).toContain('never be delivered')
  expect(bodies).toHaveLength(1)
  expect(bodies[0].discard_queued_metrics).toBeUndefined()

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Discard and save' }))
  })

  await waitFor(() => expect(bodies).toHaveLength(2))
  expect(bodies[1]).toMatchObject({
    fidelity: 'metered',
    discard_queued_metrics: true,
  })
  api.restore()
})
