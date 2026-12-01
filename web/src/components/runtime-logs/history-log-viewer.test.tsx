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

test('"Keep searching" cannot send the previous search\'s cursor while the new first page loads', async () => {
  const bodies: SearchBody[] = []
  let releaseFiltered: (() => void) | undefined

  mockApi({
    'POST /logs/search': async (request) => {
      const body = (await request.json()) as SearchBody
      bodies.push(body)
      if (body.cursor) return jsonResponse(stalledPage('later'))
      if (body.levels?.length) {
        // The first page for the new filters: held, so the previous page is
        // still on screen as placeholder data.
        await new Promise<void>((resolve) => {
          releaseFiltered = resolve
        })
        return jsonResponse(stalledPage('filtered'))
      }
      return jsonResponse(stalledPage('first'))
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

  await screen.findByRole('button', { name: /Keep searching/ })
  fireEvent.click(screen.getByRole('button', { name: 'ERROR' }))
  await waitFor(() => expect(releaseFiltered).toBeDefined())

  // The previous search's empty page is a placeholder: no continuation of
  // it is offered, and its progress is not shown under the new filters.
  expect(screen.queryByRole('button', { name: /Keep searching/ })).toBeNull()
  expect(screen.queryByText(/searched back to/)).toBeNull()
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(bodies.some((b) => b.cursor === 'first')).toBe(false)

  // Once the new first page lands, its own cursor drives the continuation.
  releaseFiltered?.()
  await waitFor(() =>
    expect(
      screen
        .getByRole('button', { name: /Keep searching/ })
        .hasAttribute('disabled')
    ).toBe(false)
  )
  fireEvent.click(screen.getByRole('button', { name: /Keep searching/ }))
  await waitFor(() => expect(bodies.some((b) => b.cursor)).toBe(true))
  const continuation = bodies.find((b) => b.cursor)
  expect(continuation?.cursor).toBe('filtered')
  expect(continuation?.levels).toEqual(['ERROR'])
})

test('a populated list says it is loading, not "Beginning of logs", while new filters load', async () => {
  let releaseFiltered: (() => void) | undefined
  const line = {
    timestamp: '2026-11-30T11:30:00Z',
    level: 'INFO',
    stream: 'stdout',
    service: 'web',
    message: 'request served',
    fields: null,
    line_id: '1',
    deploy_id: null,
    container_id: 'abcdef0123456789',
  }

  mockApi({
    'POST /logs/search': async (request) => {
      const body = (await request.json()) as SearchBody
      if (body.levels?.length) {
        await new Promise<void>((resolve) => {
          releaseFiltered = resolve
        })
        return jsonResponse({ lines: [], next_cursor: null, partial: false })
      }
      // More than one page: a cursor remains for the unfiltered search.
      return jsonResponse({
        lines: [line],
        next_cursor: 'first',
        partial: false,
        available_sources: [],
      })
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

  await screen.findByRole('button', { name: /Load older/ })
  fireEvent.click(screen.getByRole('button', { name: 'ERROR' }))
  await waitFor(() => expect(releaseFiltered).toBeDefined())

  expect(screen.getByText(/Loading results for the new filters/)).toBeTruthy()
  expect(screen.queryByText(/Beginning of logs in this time range/)).toBeNull()
  expect(screen.queryByRole('button', { name: /Load older/ })).toBeNull()

  releaseFiltered?.()
  await waitFor(() =>
    expect(screen.queryByText(/Loading results for the new filters/)).toBeNull()
  )
})

test('an empty previous page is not shown as "No logs found" while new filters load', async () => {
  let releaseFiltered: (() => void) | undefined
  mockApi({
    'POST /logs/search': async (request) => {
      const body = (await request.json()) as SearchBody
      if (body.levels?.length) {
        await new Promise<void>((resolve) => {
          releaseFiltered = resolve
        })
      }
      return jsonResponse({
        lines: [],
        next_cursor: null,
        partial: false,
        available_sources: [],
      })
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

  await screen.findByText(/No logs found for the selected filters/)
  fireEvent.click(screen.getByRole('button', { name: 'ERROR' }))
  await waitFor(() => expect(releaseFiltered).toBeDefined())
  // Still waiting on the new search: not "empty".
  expect(
    screen.queryByText(/No logs found for the selected filters/)
  ).toBeNull()

  releaseFiltered?.()
  await screen.findByText(/No logs found for the selected filters/)
})
