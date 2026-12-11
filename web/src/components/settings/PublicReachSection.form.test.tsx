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
import type { PublicReachStatus } from '@/api/client'
import { getPublicReachQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi, restoreAllMockApis } from '@/test/fetch-mock'
import { PublicReachSection } from './PublicReachSection'

installBrowserWindow()
afterEach(() => {
  cleanup()
  restoreAllMockApis()
})

const OBSERVER_A = 'https://a.observer.example.com/'
const OBSERVER_B = 'https://b.observer.example.com/'

function status(observer_url: string | null): PublicReachStatus {
  return {
    configured: observer_url !== null,
    reason: observer_url ? null : 'no reachability observer is configured',
    setup_path: observer_url ? null : '/settings#public-reach',
    observer_url,
    last_measurement: null,
  }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((r) => (resolve = r))
  return { promise, resolve }
}

function renderSection(client: QueryClient) {
  render(
    <QueryClientProvider client={client}>
      <PublicReachSection />
    </QueryClientProvider>
  )
}

function newClient(initial: PublicReachStatus) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getPublicReachQueryKey(), initial)
  return client
}

function observerInput(): HTMLInputElement {
  return screen.getByLabelText(/Observer URL/) as HTMLInputElement
}

test('a refused save is shown beside Save and cleared by the next edit', async () => {
  mockApi({
    'PUT /system/public-reach/observer': () =>
      jsonResponse(
        {
          title: 'Bad Request',
          status: 400,
          detail: 'the observer URL must not have a query string',
        },
        400
      ),
  })
  renderSection(newClient(status(null)))
  fireEvent.change(observerInput(), {
    target: { value: 'https://observer.example.com/?x=1' },
  })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  expect(
    (await screen.findByText(/must not have a query string/)).closest('form')
  ).not.toBeNull()
  fireEvent.change(observerInput(), {
    target: { value: 'https://observer.example.com/' },
  })
  await waitFor(() =>
    expect(screen.queryByText(/must not have a query string/)).toBeNull()
  )
})

test('what is typed while a save runs survives the save', async () => {
  const put = deferred<Response>()
  mockApi({
    'PUT /system/public-reach/observer': () => put.promise,
    'GET /system/public-reach': () => jsonResponse(status(OBSERVER_B)),
  })
  renderSection(newClient(status(OBSERVER_A)))
  fireEvent.change(observerInput(), { target: { value: OBSERVER_B } })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  fireEvent.change(observerInput(), {
    target: { value: 'https://c.observer.example.com/' },
  })
  put.resolve(jsonResponse(status(OBSERVER_B)))
  await waitFor(() =>
    expect(screen.queryByRole('button', { name: 'Save' })).not.toBeNull()
  )
  await new Promise((r) => setTimeout(r, 50))
  expect(observerInput().value).toBe('https://c.observer.example.com/')
})

test('a status read that started before a save cannot put the old observer back', async () => {
  const staleRead = deferred<Response>()
  let reads = 0
  mockApi({
    'GET /system/public-reach': () =>
      ++reads === 1 ? staleRead.promise : jsonResponse(status(OBSERVER_B)),
    'PUT /system/public-reach/observer': () => jsonResponse(status(OBSERVER_B)),
  })
  const client = newClient(status(OBSERVER_A))
  renderSection(client)
  // A refresh is in flight and will answer with the observer it read: A.
  void client.invalidateQueries({ queryKey: getPublicReachQueryKey() })
  await waitFor(() => expect(reads).toBe(1))
  fireEvent.change(observerInput(), { target: { value: OBSERVER_B } })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() =>
    expect(
      client.getQueryData<PublicReachStatus>(getPublicReachQueryKey())
        ?.observer_url
    ).toBe(OBSERVER_B)
  )
  staleRead.resolve(jsonResponse(status(OBSERVER_A)))
  await new Promise((r) => setTimeout(r, 50))
  expect(
    client.getQueryData<PublicReachStatus>(getPublicReachQueryKey())
      ?.observer_url
  ).toBe(OBSERVER_B)
  expect(observerInput().value).toBe(OBSERVER_B)
})

test('changing the field back to the old observer while saving another keeps it as an edit', async () => {
  const put = deferred<Response>()
  mockApi({
    'PUT /system/public-reach/observer': () => put.promise,
    'GET /system/public-reach': () => jsonResponse(status(OBSERVER_B)),
  })
  renderSection(newClient(status(OBSERVER_A)))
  fireEvent.change(observerInput(), { target: { value: OBSERVER_B } })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  fireEvent.change(observerInput(), { target: { value: OBSERVER_A } })
  put.resolve(jsonResponse(status(OBSERVER_B)))
  // The save finished (B is stored); A is now an unsaved edit of B.
  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(false)
  )
  await new Promise((r) => setTimeout(r, 50))
  expect(observerInput().value).toBe(OBSERVER_A)
  expect(
    (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement).disabled
  ).toBe(false)
})

test('a save with no edit while it ran leaves the saved observer and nothing to save', async () => {
  mockApi({
    'PUT /system/public-reach/observer': () => jsonResponse(status(OBSERVER_B)),
    'GET /system/public-reach': () => jsonResponse(status(OBSERVER_B)),
  })
  renderSection(newClient(status(OBSERVER_A)))
  fireEvent.change(observerInput(), { target: { value: OBSERVER_B } })
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() =>
    expect(
      (screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement)
        .disabled
    ).toBe(true)
  )
  await new Promise((r) => setTimeout(r, 50))
  expect(observerInput().value).toBe(OBSERVER_B)
})
