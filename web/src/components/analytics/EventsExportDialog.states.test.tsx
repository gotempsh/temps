// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fmtDateTime } from '@temps-sdk/ds'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { EventsExportDialog } from './EventsExportDialog'

installBrowserWindow()

const saved: string[] = []
const original = {
  create: window.URL.createObjectURL,
  revoke: window.URL.revokeObjectURL,
  click: window.HTMLAnchorElement.prototype.click,
}
beforeEach(() => {
  saved.length = 0
  window.URL.createObjectURL = () => 'blob:events'
  window.URL.revokeObjectURL = () => {}
  window.HTMLAnchorElement.prototype.click = function (
    this: HTMLAnchorElement
  ) {
    saved.push(this.download)
  }
})
afterEach(() => {
  cleanup()
  window.URL.createObjectURL = original.create
  window.URL.revokeObjectURL = original.revoke
  window.HTMLAnchorElement.prototype.click = original.click
})

function csv(headers: Record<string, string> = {}) {
  return new Response('event,at\npage_view,2026-12-07\n', {
    status: 200,
    headers: {
      'Content-Type': 'text/csv',
      'Content-Disposition': 'attachment; filename="events-4.csv"',
      ...headers,
    },
  })
}

function renderDialog() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  let open = true
  const view = render(
    <QueryClientProvider client={client}>
      <EventsExportDialog
        open
        onOpenChange={(next) => {
          open = next
        }}
        projectId={4}
        startDate={new Date('2026-12-01T00:00:00Z')}
        endDate={new Date('2026-12-07T00:00:00Z')}
        environmentId={2}
      />
    </QueryClientProvider>
  )
  return { view, isOpen: () => open }
}

function submit(view: ReturnType<typeof render>) {
  const form = view.baseElement.querySelector('form')
  if (!form) throw new Error('no form')
  fireEvent.submit(form)
}

test('exports the page range with the chosen event and rows, then closes', async () => {
  let url: URL | undefined
  const mock = mockApi({
    'GET /projects/4/exports/events.csv': (request) => {
      url = new URL(request.url)
      return csv()
    },
  })
  const { view, isOpen } = renderDialog()
  fireEvent.change(await view.findByLabelText(/Event/), {
    target: { value: 'signup' },
  })
  submit(view)
  await waitFor(() => expect(saved).toEqual(['events-4.csv']))
  expect(url?.searchParams.get('event_name')).toBe('signup')
  expect(url?.searchParams.get('max_rows')).toBe('100000')
  expect(url?.searchParams.get('include_crawlers')).toBe('false')
  expect(url?.searchParams.get('environment_id')).toBe('2')
  expect(url?.searchParams.get('start')).toBe('2026-12-01T00:00:00.000Z')
  expect(isOpen()).toBe(false)
  mock.restore()
})

test('two running exports are said in the dialog, with Retry', async () => {
  const mock = mockApi({
    'GET /projects/4/exports/events.csv': () =>
      jsonResponse({ status: 429, detail: 'busy' }, 429),
  })
  const { view, isOpen } = renderDialog()
  submit(view)
  expect(
    await view.findByText(/Two exports are already running on this server/)
  ).toBeTruthy()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  expect(isOpen()).toBe(true)
  mock.restore()
})

test('a file cut at the row limit says where to resume', async () => {
  const mock = mockApi({
    'GET /projects/4/exports/events.csv': () =>
      csv({ 'X-Temps-Export-Truncated': 'true' }),
  })
  const { view, isOpen } = renderDialog()
  submit(view)
  expect(
    await view.findByText(/Stopped at 100,000 rows. The last row of the file/)
  ).toBeTruthy()
  expect(saved).toEqual(['events-4.csv'])
  expect(isOpen()).toBe(true)
  mock.restore()
})

test('rows above the limit are refused before asking', async () => {
  let asked = false
  const mock = mockApi({
    'GET /projects/4/exports/events.csv': () => {
      asked = true
      return csv()
    },
  })
  const { view } = renderDialog()
  fireEvent.change(await view.findByLabelText('Rows'), {
    target: { value: '2000000' },
  })
  submit(view)
  expect(await view.findByText('At most 1,000,000 rows')).toBeTruthy()
  expect(asked).toBe(false)
  mock.restore()
})

test('the range reads in the format the rest of the console uses', async () => {
  mockApi({})
  const { view } = renderDialog()
  const start = fmtDateTime(new Date('2026-12-01T00:00:00Z'))
  const end = fmtDateTime(new Date('2026-12-07T00:00:00Z'))
  expect(
    await view.findByText(`${start} – ${end}, the range on this page.`)
  ).toBeTruthy()
})
