// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { expect, test } from 'bun:test'
import { QueryClient, QueryObserver, focusManager } from '@tanstack/react-query'
import {
  PLUGIN_PAGE_RENEWAL_MS,
  pluginManifestQueryOptions,
  pluginPagePathQueryOptions,
} from './usePlugins'
import type { PluginManifest } from '@/types/plugins'

test('returning from a CLI install refreshes even fresh manifests without polling', async () => {
  const queries = new QueryClient()
  const options = pluginManifestQueryOptions()
  let requests = 0
  const observer = new QueryObserver(queries, {
    ...options,
    initialData: [] as PluginManifest[],
    queryFn: async () => {
      requests += 1
      return [] as PluginManifest[]
    },
  })
  focusManager.setFocused(false)
  queries.mount()
  const unsubscribe = observer.subscribe(() => {})
  try {
    expect(requests).toBe(0)
    expect(options.refetchOnWindowFocus).toBe('always')
    expect('refetchInterval' in options).toBe(false)
    focusManager.setFocused(true)
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(requests).toBe(1)
  } finally {
    unsubscribe()
    queries.unmount()
    queries.clear()
    focusManager.setFocused(undefined)
  }
})

test("the address of a plugin's page is renewed before its ticket runs out, and not before", async () => {
  // The server accepts a ticket for twelve hours.
  const ticketLifetime = 12 * 60 * 60 * 1000
  expect(PLUGIN_PAGE_RENEWAL_MS).toBeLessThan(ticketLifetime)
  const options = pluginPagePathQueryOptions('reports')
  expect(options.refetchInterval).toBe(PLUGIN_PAGE_RENEWAL_MS)
  // A tab nobody looks at is renewed too: it is the one left open longest.
  expect(options.refetchIntervalInBackground).toBe(true)

  const queries = new QueryClient()
  let requests = 0
  const observer = new QueryObserver(queries, {
    ...options,
    queryFn: async () => {
      requests += 1
      return `/api/x/reports/~ticket-${requests}/ui/`
    },
  })
  focusManager.setFocused(true)
  queries.mount()
  const unsubscribe = observer.subscribe(() => {})
  try {
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(requests).toBe(1)
    // Returning to the tab does not load the page again while its address
    // is still good: that would drop what the reader was doing.
    focusManager.setFocused(false)
    focusManager.setFocused(true)
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(requests).toBe(1)

    // An address that is due, in a tab whose timer did not run (the
    // computer slept), is renewed on return to the tab.
    queries
      .getQueryCache()
      .find({ queryKey: options.queryKey })
      ?.setState({
        dataUpdatedAt: Date.now() - PLUGIN_PAGE_RENEWAL_MS - 1,
      })
    focusManager.setFocused(false)
    focusManager.setFocused(true)
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(requests).toBe(2)
    expect(observer.getCurrentResult().data).toBe(
      '/api/x/reports/~ticket-2/ui/'
    )
  } finally {
    unsubscribe()
    queries.unmount()
    queries.clear()
    focusManager.setFocused(undefined)
  }
})
