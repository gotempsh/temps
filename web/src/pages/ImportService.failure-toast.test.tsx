// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { toast } from 'sonner'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ImportService } from './ImportService'

installBrowserWindow()
afterEach(() => {
  cleanup()
  spyOn(toast, 'error').mockRestore()
})

test('a refused import says why', async () => {
  const reason =
    "Service 'billing-2' would use the Docker container name 'postgres-billing-2', which belongs to service 'billing' (id 3). Choose another name."
  const failure = spyOn(toast, 'error').mockImplementation(() => 'toast')
  const { restore } = mockApi({
    'GET /external-services/available-containers': () =>
      jsonResponse([
        {
          container_id: '0123456789abcdef',
          container_name: 'legacy-db',
          image: 'postgres:17',
          version: '17',
          service_type: 'postgres',
          is_running: true,
          exposed_ports: [5432],
        },
      ]),
    'GET /external-services/types': () => jsonResponse(['postgres']),
    'GET /external-services/types/postgres/parameters': () => jsonResponse([]),
    'POST /external-services/import': () =>
      jsonResponse(
        { title: 'Service Name Conflict', detail: reason, status: 409 },
        409
      ),
  })
  try {
    const view = render(
      <QueryClientProvider client={createAppQueryClient()}>
        <MemoryRouter>
          <BreadcrumbProvider>
            <ImportService />
          </BreadcrumbProvider>
        </MemoryRouter>
      </QueryClientProvider>
    )
    fireEvent.click(await view.findByRole('button', { name: 'Select' }))
    fireEvent.change(await view.findByLabelText('Service name'), {
      target: { value: 'billing-2' },
    })
    const submit = await view.findByRole('button', { name: 'Import database' })
    await waitFor(() => expect(submit.hasAttribute('disabled')).toBe(false))
    fireEvent.click(submit)
    await waitFor(() => expect(failure).toHaveBeenCalled())
    expect(failure).toHaveBeenCalledWith('Failed to import service', {
      description: reason,
    })
  } finally {
    restore()
  }
})
