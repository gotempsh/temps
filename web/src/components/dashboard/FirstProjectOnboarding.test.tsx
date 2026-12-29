// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import { nodeCapabilityGetQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { FirstProjectOnboarding } from './FirstProjectOnboarding'

test('an empty install offers a running app in one click, before the other goals', () => {
  const client = new QueryClient()
  client.setQueryData(nodeCapabilityGetQueryKey(), {
    schedulable: true,
    can_manage_nodes: true,
    setup_path: '/settings/nodes',
  })
  const markup = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <FirstProjectOnboarding />
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  const sample = markup.indexOf('Deploy sample app')
  expect(sample).toBeGreaterThan(-1)
  expect(sample).toBeLessThan(
    markup.indexOf('What would you like to try first?')
  )
  expect(markup).toContain('href="/projects/new?source=templates"')
  expect(markup).toContain('href="/sandboxes?new=sandbox"')
  expect(markup).toContain('Send email')
  expect(markup).toContain('Monitor an app')
})
