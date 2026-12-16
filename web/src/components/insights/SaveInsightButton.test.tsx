// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/react'
import type { SavedInsightResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SaveInsightDialog } from './SaveInsightButton'

installBrowserWindow()
afterEach(cleanup)

test('clearing the description sends an empty string, which clears it', async () => {
  const sent: unknown[] = []
  mockApi({
    'PATCH /projects/7/saved-insights/3': async (request) => {
      sent.push(await request.json())
      return jsonResponse({ id: 3, name: 'Weekly', description: null })
    },
  })
  render(
    <QueryClientProvider client={new QueryClient()}>
      <SaveInsightDialog
        open
        onOpenChange={() => {}}
        projectId={7}
        defaultName="Weekly"
        existing={
          {
            id: 3,
            name: 'Weekly',
            description: 'Old words',
          } as SavedInsightResponse
        }
      />
    </QueryClientProvider>
  )
  fireEvent.change(screen.getByDisplayValue('Old words'), {
    target: { value: '' },
  })
  fireEvent.click(screen.getByRole('button', { name: 'Rename' }))
  await waitFor(() => expect(sent).toHaveLength(1))
  // `null` would leave the old description in place.
  expect(sent[0]).toEqual({ name: 'Weekly', description: '' })
})
