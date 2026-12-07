// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { mockApi } from '@/test/fetch-mock'
import type { DimensionKey } from './DimensionList-shared'
import { BreakdownActions } from './BreakdownActions'

installBrowserWindow()
afterEach(cleanup)

async function exportedLevel(dimension: DimensionKey): Promise<string | null> {
  let level = null as string | null
  const api = mockApi({
    'GET /projects/4/exports/breakdown.csv': (request) => {
      level = new URL(request.url).searchParams.get('aggregation_level')
      return new Response('value,count\n', {
        headers: { 'Content-Type': 'text/csv' },
      })
    },
  })
  const view = render(
    <QueryClientProvider client={new QueryClient()}>
      <BreakdownActions
        project={{ id: 4, slug: 'shop' } as ProjectResponse}
        dimension={dimension}
        startDate={new Date('2026-11-30T00:00:00Z')}
        endDate={new Date('2026-12-07T00:00:00Z')}
        environmentId={undefined}
      />
    </QueryClientProvider>
  )
  fireEvent.click(view.getByRole('button', { name: /Export CSV/ }))
  await waitFor(() => expect(level).not.toBeNull())
  api.restore()
  cleanup()
  return level
}

test('a breakdown CSV counts what its page counts', async () => {
  expect(await exportedLevel('browsers')).toBe('visitors')
  expect(await exportedLevel('events')).toBe('events')
})
