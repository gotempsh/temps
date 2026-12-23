// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, render, screen } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { FlagResponse } from '@/api/client/types.gen'
import { experiment } from '@/components/experiments/fixtures.test-data'
import { installBrowserWindow } from '@/test/dom'
import { FlagDetailSheet } from './FlagDetailSheet'

installBrowserWindow()
afterEach(cleanup)

const flag: FlagResponse = {
  id: 3,
  key: 'checkout-button',
  value_type: 'string',
  default_value: 'control',
  description: null,
  client_visible: true,
  environments: [],
  exposure_sample_rate: 1,
  variants: [
    { key: 'control', value: 'control' },
    { key: 'new-layout', value: 'new-layout' },
  ],
  archived_at: null,
  last_evaluated_at: null,
  created_at: '2026-12-01T10:00:00Z',
  updated_at: '2026-12-01T10:00:00Z',
} as FlagResponse

function sheet(running: boolean) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, enabled: false } },
  })
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <FlagDetailSheet
          projectId={4}
          projectSlug="shop"
          runningExperiment={running ? experiment() : undefined}
          flag={flag}
          environments={[]}
          open
          onOpenChange={() => {}}
          onChanged={() => {}}
        />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a flag under a running experiment cannot be archived, and says why', () => {
  sheet(true)
  const button = screen.getByRole('button', { name: /Archive flag/ })
  expect(button.hasAttribute('disabled')).toBe(true)
  expect(document.body.textContent).toContain(
    'runs on this flag. Stop it before archiving the flag.'
  )
})

test('a flag with no running experiment can be archived', () => {
  sheet(false)
  const button = screen.getByRole('button', { name: /Archive flag/ })
  expect(button.hasAttribute('disabled')).toBe(false)
})
