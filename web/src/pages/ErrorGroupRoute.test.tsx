// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter, Route, Routes, useLocation } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { ErrorGroupRoute } from './ErrorGroupRoute'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 3, slug: 'shop' } as ProjectResponse
const GROUPS = '/projects/3/error-groups'

function Landed() {
  const location = useLocation()
  return <p>landed {location.pathname + location.search}</p>
}

function renderAt(url: string) {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={[url]}>
        <Routes>
          <Route
            path="/projects/shop/errors/:errorGroupId"
            element={<ErrorGroupRoute project={project} />}
          />
          <Route path="/projects/shop/errors/12" element={<Landed />} />
          <Route
            path="/projects/shop/errors/12/event/77"
            element={<Landed />}
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const page = (data: Array<{ id: number; short_id: string }>) => ({
  data,
  page: 1,
  page_size: 5,
  total_count: data.length,
})

describe('errors/<short ID>', () => {
  test('opens the group the short ID names, keeping the query', async () => {
    mockApi({
      [`GET ${GROUPS}`]: () =>
        jsonResponse(
          page([
            { id: 120, short_id: 'SHOP-120' },
            { id: 12, short_id: 'SHOP-12' },
          ])
        ),
    })
    const view = renderAt('/projects/shop/errors/shop-12?tab=events')
    expect(
      await view.findByText('landed /projects/shop/errors/12?tab=events')
    ).toBeTruthy()
  })

  test('an unknown short ID says so, with the way back', async () => {
    mockApi({
      [`GET ${GROUPS}`]: () =>
        jsonResponse(page([{ id: 120, short_id: 'SHOP-120' }])),
    })
    const view = renderAt('/projects/shop/errors/SHOP-12')
    expect(
      await view.findByText('No issue SHOP-12 in this service')
    ).toBeTruthy()
    expect(
      view.getByRole('link', { name: 'All issues' }).getAttribute('href')
    ).toBe('/projects/shop/errors')
  })

  test('a failed lookup is not "no such issue"', async () => {
    mockApi({
      [`GET ${GROUPS}`]: () => jsonResponse({ title: 'Internal' }, 500),
    })
    const view = renderAt('/projects/shop/errors/SHOP-12')
    expect(await view.findByText('Issue SHOP-12 unavailable')).toBeTruthy()
    expect(view.queryByText('No issue SHOP-12 in this service')).toBeNull()
  })
})

describe('errors/<SDK event ID>', () => {
  const EVENT_ID = '0123456789abcdef0123456789abcdef'
  const LOOKUP = `/projects/3/errors/events/by-sentry-id/${EVENT_ID}`

  test('opens the event in its issue', async () => {
    mockApi({
      [`GET ${LOOKUP}`]: () =>
        jsonResponse({ event: { id: 77 }, group: { id: 12 } }),
    })
    const view = renderAt(
      '/projects/shop/errors/01234567-89ab-cdef-0123-456789abcdef'
    )
    expect(
      await view.findByText('landed /projects/shop/errors/12/event/77')
    ).toBeTruthy()
  })

  test('an event ID of only digits is looked up, not read as a group number', async () => {
    const digits = '01234567890123456789012345678901'
    mockApi({
      [`GET /projects/3/errors/events/by-sentry-id/${digits}`]: () =>
        jsonResponse({ event: { id: 77 }, group: { id: 12 } }),
    })
    const view = renderAt(`/projects/shop/errors/${digits}`)
    expect(
      await view.findByText('landed /projects/shop/errors/12/event/77')
    ).toBeTruthy()
  })

  test('an unknown event ID says so', async () => {
    mockApi({
      [`GET ${LOOKUP}`]: () =>
        jsonResponse({ title: 'Not Found', status: 404 }, 404),
    })
    const view = renderAt(`/projects/shop/errors/${EVENT_ID}`)
    expect(
      await view.findByText(`No event ${EVENT_ID} in this project`)
    ).toBeTruthy()
  })

  test('a failed lookup is not "no such event"', async () => {
    mockApi({
      [`GET ${LOOKUP}`]: () => jsonResponse({ title: 'Internal' }, 500),
    })
    const view = renderAt(`/projects/shop/errors/${EVENT_ID}`)
    expect(await view.findByText(`Event ${EVENT_ID} unavailable`)).toBeTruthy()
  })
})
