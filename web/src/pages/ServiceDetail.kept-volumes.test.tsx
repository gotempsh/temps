// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { toast } from 'sonner'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ServiceDetail } from './ServiceDetail'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'success').mockRestore()
  spyOn(toast, 'warning').mockRestore()
  spyOn(toast, 'error').mockRestore()
})

const member = (id: number, role: string, ordinal: number, name: string) => ({
  id,
  role,
  container_name: name,
  status: 'running',
  ordinal,
})

const node = (nodename: string, state: string) => ({
  candidate_priority: 50,
  goal_state: state,
  health: 1,
  nodehost: nodename,
  nodename,
  nodeport: 6011,
  replication_quorum: true,
  reported_state: state,
  seconds_since_report: 2,
})

/**
 * Remove a replica of a cluster whose server answers with `answer`, and wait
 * for the notice that says how it went.
 */
async function removeReplica(answer: () => Response) {
  const done = spyOn(toast, 'success').mockImplementation(() => 'id')
  const failed = spyOn(toast, 'error').mockImplementation(() => 'id')
  const warning = spyOn(toast, 'warning').mockImplementation(() => 'id')
  mockApi({
    'GET /external-services/3': () =>
      jsonResponse({
        sensitive_parameters: [],
        current_parameters: {},
        service: {
          id: 3,
          name: 'orders',
          service_type: 'postgres',
          status: 'running',
          topology: 'cluster',
          members: [
            member(10, 'monitor', 0, 'postgres-orders-monitor'),
            member(11, 'replica', 1, 'postgres-orders-1'),
            member(12, 'replica', 2, 'postgres-orders-2'),
            member(13, 'replica', 3, 'postgres-orders-3'),
          ],
          created_at: '2026-01-01T00:00:00Z',
          updated_at: '2026-01-01T00:00:00Z',
        },
      }),
    'GET /external-services/3/cluster-health': () =>
      jsonResponse({
        checked_at: '2026-12-04T13:50:00Z',
        members: [
          node('postgres-orders-1', 'primary'),
          node('postgres-orders-2', 'secondary'),
          node('postgres-orders-3', 'secondary'),
        ],
        monitor_error: null,
        monitor_response_ms: 3,
        protection: { state: 'protected', detail: 'Protected' },
      }),
    'DELETE /external-services/3/members/12': answer,
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/storage/3']}>
        <BreadcrumbProvider>
          <Routes>
            <Route path="/storage/:id" element={<ServiceDetail />} />
          </Routes>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.click(
    await screen.findByRole('button', { name: 'Remove postgres-orders-2' })
  )
  fireEvent.click(await screen.findByRole('button', { name: 'Remove' }))
  await waitFor(() =>
    expect(done.mock.calls.length + failed.mock.calls.length).toBe(1)
  )
  return { done, failed, warning }
}

test('a volume the removal of a member left is named', async () => {
  const { done, warning } = await removeReplica(() =>
    jsonResponse({
      kept_volumes: [
        {
          volume_name: 'postgres-orders-2_data',
          node_id: 3,
          reason: 'Another service may use it.',
        },
      ],
    })
  )
  expect(done).toHaveBeenCalledWith('Cluster member removed')
  expect(warning).toHaveBeenCalledTimes(1)
  expect(warning).toHaveBeenCalledWith(
    'Volume postgres-orders-2_data was left on node 3',
    expect.objectContaining({ description: 'Another service may use it.' })
  )
})

test('a removal that left nothing says nothing about volumes', async () => {
  const { done, warning } = await removeReplica(
    () => new Response(null, { status: 204 })
  )
  expect(done).toHaveBeenCalledWith('Cluster member removed')
  expect(warning).not.toHaveBeenCalled()
})

test('a refused removal says why', async () => {
  const { done, failed } = await removeReplica(() =>
    jsonResponse(
      {
        title: 'Cluster Member Removal Incomplete',
        status: 409,
        detail: 'The failover monitor has not confirmed the drop.',
      },
      409
    )
  )
  expect(done).not.toHaveBeenCalled()
  expect(failed).toHaveBeenCalledWith('Failed to remove cluster member', {
    description: 'The failover monitor has not confirmed the drop.',
  })
})
