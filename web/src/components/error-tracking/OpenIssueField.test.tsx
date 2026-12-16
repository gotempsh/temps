// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { OpenIssueField } from './OpenIssueField'

installBrowserWindow()
afterEach(cleanup)

test('following the issue template link keeps the rule draft', async () => {
  mockApi({
    'GET /projects/3/error-tracking/source-control': () =>
      jsonResponse({
        configured: true,
        provider: 'github',
        repository: 'example/shop',
      }),
  })
  let left = 0
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter>
        <OpenIssueField
          projectId={3}
          projectSlug="shop"
          checked
          onCheckedChange={() => {}}
          onLeave={() => {
            left += 1
          }}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const link = await view.findByRole('link', { name: 'issue template' })
  expect(link.getAttribute('href')).toBe('/projects/shop/errors/automation')
  fireEvent.click(link)
  expect(left).toBe(1)
})
