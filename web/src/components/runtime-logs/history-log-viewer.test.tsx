// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import HistoryLogViewer from './history-log-viewer'

installBrowserWindow()
afterEach(cleanup)

interface SearchBody {
  cursor?: string
  levels?: string[]
}

/** An empty page that stopped on the search budget, with a cursor to resume. */
const stalledPage = (cursor: string) => ({
  lines: [],
  next_cursor: cursor,
  partial: true,
  scanned_back_to: '2026-11-30T11:15:00Z',
  available_sources: [],
})

test('a "Keep searching" reply that lands after the filters change is discarded', async () => {
  const bodies: SearchBody[] = []
  let releaseStale: (() => void) | undefined

  mockApi({
    'POST /logs/search': async (request) => {
      const body = (await request.json()) as SearchBody
      bodies.push(body)
      if (body.cursor === 'first') {
        // The continuation of the original (unfiltered) search: held until
        // the filters have changed, then answered with that search's cursor.
        await new Promise<void>((resolve) => {
          releaseStale = resolve
        })
        return jsonResponse(stalledPage('stale'))
      }
      if (body.cursor) return jsonResponse(stalledPage('later'))
      return jsonResponse(
        stalledPage(body.levels?.length ? 'filtered' : 'first')
      )
    },
  })

  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <HistoryLogViewer
          project={{ id: 17, slug: 'web', name: 'web' } as ProjectResponse}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )

  // The unfiltered search stalls; continue it, and leave that request open.
  fireEvent.click(await screen.findByRole('button', { name: /Keep searching/ }))
  await waitFor(() => expect(releaseStale).toBeDefined())

  // Change the filters while it is in flight; the new search stalls too.
  fireEvent.click(screen.getByRole('button', { name: 'ERROR' }))
  await waitFor(() =>
    expect(bodies.some((b) => b.levels?.includes('ERROR') && !b.cursor)).toBe(
      true
    )
  )

  // The stale reply arrives now. It must not install its cursor.
  releaseStale?.()
  await new Promise((resolve) => setTimeout(resolve, 20))

  const button = await screen.findByRole('button', { name: /Keep searching/ })
  await waitFor(() => expect(button.hasAttribute('disabled')).toBe(false))
  fireEvent.click(button)

  await waitFor(() => {
    const last = bodies[bodies.length - 1]
    expect(last.cursor).toBeDefined()
  })
  const continuation = bodies[bodies.length - 1]
  // The new search's own cursor, sent with the new search's filters.
  expect(continuation.cursor).toBe('filtered')
  expect(continuation.levels).toEqual(['ERROR'])
})
