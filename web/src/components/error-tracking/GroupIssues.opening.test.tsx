// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { GroupIssues } from './GroupIssues'

installBrowserWindow()
afterEach(cleanup)

function renderIssues() {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <GroupIssues projectId={3} groupId={9} groupTitle="TypeError" />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const configured = {
  configured: true,
  repository: 'acme/shop',
  reason: null,
  setup_path: null,
}

test('an issue an alert rule is opening shows as Opening…, not as none', async () => {
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse(configured),
    'GET /projects/3/error-groups/9/issues': () =>
      jsonResponse({ data: [], opening: true }),
  })
  const view = renderIssues()
  expect(
    await view.findByText(/An alert rule is opening an issue for this error/)
  ).toBeTruthy()
  expect(view.queryByText('No issue tracks this error yet.')).toBeNull()
})

test('with nothing linked or opening it says no issue tracks it', async () => {
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse(configured),
    'GET /projects/3/error-groups/9/issues': () =>
      jsonResponse({ data: [], opening: false }),
  })
  const view = renderIssues()
  expect(await view.findByText('No issue tracks this error yet.')).toBeTruthy()
  expect(view.queryByText(/Opening…/)).toBeNull()
})
