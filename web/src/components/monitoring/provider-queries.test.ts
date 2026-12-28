// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { QueryClient, QueryObserver } from '@tanstack/react-query'
import {
  emailStatusQueryKey,
  getAccountEmailSetupQueryKey,
  getNotificationProviderQueryKey,
  listNotificationProvidersQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import {
  allNotificationProvidersOptions,
  refreshProviderReads,
} from './provider-queries'

function seeded() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(listNotificationProvidersQueryKey(), [])
  client.setQueryData(getNotificationProviderQueryKey({ path: { id: 3 } }), {})
  client.setQueryData(getNotificationProviderQueryKey({ path: { id: 4 } }), {})
  client.setQueryData(emailStatusQueryKey(), {})
  client.setQueryData(getAccountEmailSetupQueryKey(), {})
  client.setQueryData(allNotificationProvidersOptions().queryKey, [])
  return client
}

const invalidated = (client: QueryClient, key: readonly unknown[]) =>
  client.getQueryState(key)?.isInvalidated

test('a provider write refreshes the list, that provider and the email status', async () => {
  const client = seeded()
  await refreshProviderReads(client, 3)
  expect(invalidated(client, listNotificationProvidersQueryKey())).toBe(true)
  expect(invalidated(client, allNotificationProvidersOptions().queryKey)).toBe(
    true
  )
  expect(invalidated(client, getAccountEmailSetupQueryKey())).toBe(true)
  expect(invalidated(client, emailStatusQueryKey())).toBe(true)
  expect(
    invalidated(client, getNotificationProviderQueryKey({ path: { id: 3 } }))
  ).toBe(true)
  expect(
    invalidated(client, getNotificationProviderQueryKey({ path: { id: 4 } }))
  ).toBe(false)
})

test('without a provider id it still refreshes the list and the email status', async () => {
  const client = seeded()
  await refreshProviderReads(client)
  expect(invalidated(client, listNotificationProvidersQueryKey())).toBe(true)
  expect(invalidated(client, emailStatusQueryKey())).toBe(true)
})

/**
 * A read whose answers the test releases: each call waits for the next
 * `answer`, so the test decides when a response arrives.
 */
function heldRead<T>() {
  const pending: Array<(value: T) => void> = []
  return {
    calls: () => pending.length,
    queryFn: () => new Promise<T>((resolve) => pending.push(resolve)),
    answer: (call: number, value: T) => pending[call](value),
  }
}

test('a read pending before the save does not undo the refresh after it', async () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  const setup = heldRead<{ configured: boolean }>()
  const status = heldRead<{ status: string }>()
  // The page and the banner are mounted: both first reads are in flight.
  const observers = [
    new QueryObserver(client, {
      queryKey: getAccountEmailSetupQueryKey(),
      queryFn: setup.queryFn,
    }),
    new QueryObserver(client, {
      queryKey: emailStatusQueryKey(),
      queryFn: status.queryFn,
    }),
  ]
  const unsubscribe = observers.map((observer) => observer.subscribe(() => {}))
  expect(setup.calls()).toBe(1)
  expect(status.calls()).toBe(1)

  // The save lands while those reads are still pending.
  const refreshed = refreshProviderReads(client)
  await Promise.resolve()
  // Their answers, from before the save, arrive afterwards.
  setup.answer(0, { configured: false })
  status.answer(0, { status: 'not_configured' })
  await new Promise((resolve) => setTimeout(resolve, 0))

  // A second read started after the save, and its answer is what remains.
  expect(setup.calls()).toBe(2)
  expect(status.calls()).toBe(2)
  setup.answer(1, { configured: true })
  status.answer(1, { status: 'configured' })
  await refreshed
  expect(client.getQueryData(getAccountEmailSetupQueryKey())).toEqual({
    configured: true,
  })
  expect(client.getQueryData(emailStatusQueryKey())).toEqual({
    status: 'configured',
  })
  unsubscribe.forEach((stop) => stop())
  client.clear()
})
