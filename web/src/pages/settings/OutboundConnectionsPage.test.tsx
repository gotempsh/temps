// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { getOutboundConnectionsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { OutboundConnectionsResponse } from '@/api/client/types.gen'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { OutboundConnectionsPage } from './OutboundConnectionsPage'

installBrowserWindow()
afterEach(cleanup)

const open: OutboundConnectionsResponse = {
  private_server: false,
  public_address: null,
  destinations: [
    {
      id: 'update_check',
      title: 'Update check',
      trigger: 'automatic',
      hosts: ['api.example.com'],
      ports: ['443/tcp'],
      purpose: 'Looks for a newer release.',
      when: 'Every two hours',
      stopped_by: 'Settings > Outgoing connections > Private server',
      stopped_by_private_server: true,
      stopped: false,
    },
  ],
}

function mount(
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
) {
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <BreadcrumbProvider>
          <OutboundConnectionsPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('lists the addresses, and saves the setting with the address entered', async () => {
  const bodies: unknown[] = []
  mockApi({
    'GET /settings/outbound-connections': () => jsonResponse(open),
    'PATCH /settings/private-server': async (request) => {
      const body = await request.json()
      bodies.push(body)
      return jsonResponse({
        ...open,
        private_server: true,
        public_address: body.public_address,
        destinations: open.destinations.map((entry) => ({
          ...entry,
          stopped: true,
        })),
      })
    },
  })
  const page = mount()
  await page.findByText('Update check')
  expect(page.queryByText('Stopped')).toBeNull()

  fireEvent.click(page.getByRole('switch'))
  // Without an address the page says what stops working.
  await page.findByText('No public address')
  fireEvent.change(page.getByLabelText('Public address'), {
    target: { value: ' 203.0.113.7 ' },
  })
  fireEvent.click(page.getByRole('button', { name: 'Save' }))

  await page.findByText('Stopped')
  expect(bodies).toEqual([{ enabled: true, public_address: '203.0.113.7' }])
})

test('a read that started before the save does not bring the old setting back', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  let reads = 0
  let answerOldRead: (response: Response) => void = () => {}
  mockApi({
    'GET /settings/outbound-connections': () =>
      ++reads === 1
        ? jsonResponse(open)
        : new Promise<Response>((resolve) => {
            answerOldRead = resolve
          }),
    'PATCH /settings/private-server': () =>
      jsonResponse({
        ...open,
        private_server: true,
        destinations: open.destinations.map((entry) => ({
          ...entry,
          stopped: true,
        })),
      }),
  })
  // What the settings page shows is cached and mentions the setting too.
  client.setQueryData(['platform-settings'], { stale: false })
  const page = mount(client)
  await page.findByText('Update check')

  void client.refetchQueries({ queryKey: getOutboundConnectionsQueryKey() })
  await waitFor(() => expect(reads).toBe(2))
  fireEvent.click(page.getByRole('switch'))
  fireEvent.click(page.getByRole('button', { name: 'Save' }))
  await page.findByText('Stopped')
  answerOldRead(jsonResponse(open))
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(page.queryByText('Stopped')).not.toBeNull()
  expect(client.getQueryState(['platform-settings'])?.isInvalidated).toBe(true)
})

test('saving an address leaves a mode somebody else changed meanwhile alone', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const bodies: unknown[] = []
  let stored = open
  mockApi({
    'GET /settings/outbound-connections': () => jsonResponse(stored),
    'PATCH /settings/private-server': async (request) => {
      const body = await request.json()
      bodies.push(body)
      stored = { ...stored, ...body }
      return jsonResponse(stored)
    },
  })
  const page = mount(client)
  await page.findByText('Update check')
  fireEvent.change(page.getByLabelText('Public address'), {
    target: { value: '203.0.113.7' },
  })

  // The refreshed mode is shown, and what was typed stays.
  stored = { ...open, private_server: true }
  await client.refetchQueries({ queryKey: getOutboundConnectionsQueryKey() })
  await waitFor(() =>
    expect(page.getByRole('switch').getAttribute('aria-checked')).toBe('true')
  )
  expect(
    (page.getByLabelText('Public address') as HTMLInputElement).value
  ).toBe('203.0.113.7')

  const save = page.getByRole('button', { name: 'Save' }) as HTMLButtonElement
  fireEvent.click(save)
  await waitFor(() =>
    expect(bodies).toEqual([{ public_address: '203.0.113.7' }])
  )
  await waitFor(() => expect(save.disabled).toBe(true))
})

test('nothing can be edited while a save is running, so its answer loses no edit', async () => {
  let answer: (response: Response) => void = () => {}
  mockApi({
    'GET /settings/outbound-connections': () => jsonResponse(open),
    'PATCH /settings/private-server': () =>
      new Promise<Response>((resolve) => {
        answer = resolve
      }),
  })
  const page = mount()
  await page.findByText('Update check')
  const fields = page.getByLabelText('Public address').closest('fieldset')
  const editable = () =>
    fields?.contains(page.getByRole('switch')) && !fields.disabled
  expect(editable()).toBe(true)
  fireEvent.click(page.getByRole('switch'))
  fireEvent.click(page.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(editable()).toBe(false))
  answer(jsonResponse({ ...open, private_server: true }))
  await waitFor(() => expect(editable()).toBe(true))
})

test('the ports are shown next to the hosts on a narrow screen too', async () => {
  mockApi({
    'GET /settings/outbound-connections': () => jsonResponse(open),
  })
  const page = mount()
  await page.findByText('Update check')
  const name = page.getByText('Update check').closest('td')
  expect(name?.textContent).toContain('443/tcp')
})

test('an address that is not one is refused before it is sent', async () => {
  const sent: string[] = []
  mockApi({
    'GET /settings/outbound-connections': () => jsonResponse(open),
    'PATCH /settings/private-server': () => {
      sent.push('patch')
      return jsonResponse(open)
    },
  })
  const page = mount()
  await page.findByText('Update check')
  fireEvent.change(page.getByLabelText('Public address'), {
    target: { value: 'console.example.com' },
  })
  fireEvent.click(page.getByRole('button', { name: 'Save' }))
  await page.findByText('Enter an IPv4 or IPv6 address')
  expect(sent).toEqual([])
})

test('a failed load says why and offers a retry', async () => {
  let reads = 0
  mockApi({
    'GET /settings/outbound-connections': () =>
      ++reads === 1
        ? jsonResponse({ title: 'Broken', detail: 'database is down' }, 500)
        : jsonResponse(open),
  })
  const page = mount()
  await page.findByText(/database is down/)
  fireEvent.click(page.getByRole('button', { name: 'Retry' }))
  await waitFor(() => page.getByText('Update check'))
})
