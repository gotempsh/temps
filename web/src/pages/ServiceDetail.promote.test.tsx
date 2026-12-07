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

// A refused Promote that records no switchover status (here a missing
// permission) must still say why: the mutation's own onError replaces the
// app-wide handler that would otherwise announce it.
test('a refused Promote says why', async () => {
  const failure = spyOn(toast, 'error').mockImplementation(() => 'id')
  const api = mockApi({
    'GET /external-services/3': () =>
      jsonResponse({
        sensitive_parameters: [],
        current_parameters: {},
        service: {
          id: 3,
          name: 'orders-db',
          service_type: 'postgres',
          status: 'running',
          topology: 'cluster',
          members: [
            member(10, 'monitor', 0, 'postgres-orders-monitor'),
            member(11, 'replica', 1, 'postgres-orders-1'),
            member(12, 'replica', 2, 'postgres-orders-2'),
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
        ],
        monitor_error: null,
        monitor_response_ms: 3,
        protection: { state: 'protected', detail: 'Protected' },
      }),
    'POST /external-services/3/members/12/promote': () =>
      jsonResponse(
        {
          title: 'Forbidden',
          status: 403,
          detail: 'Missing permission: ExternalServicesWrite',
        },
        403
      ),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: { queries: { retry: false } },
        })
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
    await screen.findByRole('button', {
      name: 'Promote postgres-orders-2 to primary',
    })
  )
  fireEvent.click(await screen.findByRole('button', { name: 'Promote' }))

  await waitFor(() =>
    expect(api.called('POST', '/external-services/3/members/12/promote')).toBe(
      true
    )
  )
  await waitFor(() =>
    expect(failure).toHaveBeenCalledWith('Failed to promote cluster member', {
      description: 'Missing permission: ExternalServicesWrite',
    })
  )
})
