// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { mockApi } from '@/test/fetch-mock'
import type { DimensionKey } from './DimensionList-shared'
import { BreakdownActions } from './BreakdownActions'

installBrowserWindow()

// Saving the file clicks a download link; a real click would navigate the
// shared test window, so it is recorded instead.
const saved: string[] = []
const original = {
  create: window.URL.createObjectURL,
  revoke: window.URL.revokeObjectURL,
  click: window.HTMLAnchorElement.prototype.click,
}
beforeEach(() => {
  saved.length = 0
  window.URL.createObjectURL = () => 'blob:breakdown'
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

async function exported(
  dimension: DimensionKey,
  url = '/'
): Promise<URLSearchParams | null> {
  let params = null as URLSearchParams | null
  const api = mockApi({
    'GET /projects/4/exports/breakdown.csv': (request) => {
      params = new URL(request.url).searchParams
      return new Response('value,count\n', {
        headers: { 'Content-Type': 'text/csv' },
      })
    },
  })
  const view = render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter initialEntries={[url]}>
        <BreakdownActions
          project={{ id: 4, slug: 'shop' } as ProjectResponse}
          dimension={dimension}
          startDate={new Date('2026-11-30T00:00:00Z')}
          endDate={new Date('2026-12-07T00:00:00Z')}
          environmentId={undefined}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.click(view.getByRole('button', { name: /Export CSV/ }))
  await waitFor(() => expect(saved.length).toBe(1))
  api.restore()
  cleanup()
  return params
}

test('a breakdown CSV counts what its page counts', async () => {
  const browsers = await exported('browsers')
  expect(browsers?.get('aggregation_level')).toBe('visitors')
  expect(browsers?.get('custom_events_only')).toBeNull()
  saved.length = 0
  // The events page lists custom events only, so its file does too.
  const events = await exported('events')
  expect(events?.get('aggregation_level')).toBe('events')
  expect(events?.get('custom_events_only')).toBe('true')
})

test('a page opened with a saved row limit exports that many', async () => {
  const limited = await exported('browsers', '/?limit=5')
  expect(limited?.get('limit')).toBe('5')
})
