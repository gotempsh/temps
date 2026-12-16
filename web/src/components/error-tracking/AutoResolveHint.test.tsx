// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AutoResolveHint } from './AutoResolveHint'

installBrowserWindow()
afterEach(() => {
  cleanup()
  window.localStorage.clear()
})

const AUTO_RESOLVE = '/projects/3/error-auto-resolve'
const off = {
  after_hours: null,
  min_hours: 1,
  max_hours: 720,
  preview_hours: 168,
  would_resolve: 34,
}

function renderHint() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: {
            queries: { retry: false },
            mutations: { retry: false },
          },
        })
      }
    >
      <MemoryRouter>
        <AutoResolveHint projectId={3} projectSlug="shop" />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('Turn on auto-resolve saves a week in one click', async () => {
  let saved: unknown = null
  mockApi({
    [`GET ${AUTO_RESOLVE}`]: () =>
      jsonResponse(saved ? { ...off, after_hours: 168 } : off),
    [`PUT ${AUTO_RESOLVE}`]: async (request) => {
      saved = await request.json()
      return jsonResponse({ ...off, after_hours: 168 })
    },
  })
  const view = renderHint()
  expect(
    await view.findByText(
      /^34 issues have had no events for 7 days\. Auto-resolve would close them/
    )
  ).toBeTruthy()
  expect(
    view.getByRole('link', { name: 'Change window' }).getAttribute('href')
  ).toBe('/projects/shop/errors/automation#setting-error-auto-resolve')
  fireEvent.click(view.getByRole('button', { name: 'Turn on auto-resolve' }))
  await waitFor(() => expect(saved).toEqual({ after_hours: 168 }))
})

test('Dismiss hides it for the service', async () => {
  mockApi({ [`GET ${AUTO_RESOLVE}`]: () => jsonResponse(off) })
  const view = renderHint()
  fireEvent.click(await view.findByRole('button', { name: 'Dismiss' }))
  expect(view.queryByText(/issues have had no events/)).toBeNull()
  cleanup()
  const again = renderHint()
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(again.queryByText(/issues have had no events/)).toBeNull()
})
