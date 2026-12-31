// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { QueryClient } from '@tanstack/react-query'
import {
  getOwnSsoLinkQueryKey,
  listOwnSessionsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { refreshOwnSessions } from './own-sessions'

test('every page of the session list is re-read, and nothing else', async () => {
  const client = new QueryClient()
  const pages = [1, 2].map((page) =>
    listOwnSessionsQueryKey({ query: { page, page_size: 10 } })
  )
  for (const key of pages) client.setQueryData(key, { items: [], total: 0 })
  client.setQueryData(getOwnSsoLinkQueryKey(), { identities: [] })

  await refreshOwnSessions(client)

  for (const key of pages) {
    expect(client.getQueryState(key)?.isInvalidated, JSON.stringify(key)).toBe(
      true
    )
  }
  expect(client.getQueryState(getOwnSsoLinkQueryKey())?.isInvalidated).toBe(
    false
  )
})
