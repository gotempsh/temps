// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { DeleteServiceButton } from './DeleteServiceButton'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

async function deleteOrders(answer: () => Response) {
  const api = mockApi({ 'DELETE /external-services/7': answer })
  let deleted = 0
  const view = render(
    <QueryClientProvider client={new QueryClient()}>
      <DeleteServiceButton
        serviceId={7}
        serviceName="orders"
        onSuccess={() => deleted++}
      />
      <Toaster />
    </QueryClientProvider>
  )
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Delete orders' }))
  })
  await act(async () => {
    fireEvent.change(await view.findByRole('textbox'), {
      target: { value: 'orders' },
    })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Delete/ }))
  })
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 50))
  })
  api.restore()
  return { view, deleted }
}

test('a volume the deletion left is named, with how to remove it', async () => {
  const { view, deleted } = await deleteOrders(() =>
    jsonResponse({
      kept_volumes: [
        {
          volume_name: 'postgres-orders-1_data',
          reason: 'Remove it with `docker volume rm postgres-orders-1_data`.',
        },
        {
          volume_name: 'postgres-orders-2_data',
          node_id: 3,
          reason: 'Another service may use it.',
        },
      ],
    })
  )
  expect(deleted).toBe(1)
  expect(
    view.getByText(
      'Volume postgres-orders-1_data was left on the control plane'
    )
  ).toBeTruthy()
  expect(
    view.getByText('Volume postgres-orders-2_data was left on node 3')
  ).toBeTruthy()
  expect(view.getByText(/docker volume rm postgres-orders-1_data/)).toBeTruthy()
})

test('a deletion that left nothing says nothing about volumes', async () => {
  const { view, deleted } = await deleteOrders(
    () => new Response(null, { status: 204 })
  )
  expect(deleted).toBe(1)
  expect(view.queryByText(/was left on/)).toBeNull()
})
