// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { waitFor } from '@testing-library/react'
import { preloadInBackground } from './preload-pages'

const connection = Object.getOwnPropertyDescriptor(navigator, 'connection')
afterEach(() => {
  if (connection) Object.defineProperty(navigator, 'connection', connection)
  else delete (navigator as { connection?: unknown }).connection
})

/** Pages that record when they are asked for and arrive when told to. */
function recorder() {
  const asked: string[] = []
  const arrive = new Map<string, (arrived: boolean) => void>()
  const page = (name: string) => ({
    preload: () => {
      asked.push(name)
      return new Promise<boolean>((resolve) => arrive.set(name, resolve))
    },
  })
  return { asked, arrive, page }
}

/** Long enough for a page that must not be asked for to be asked for. */
const settle = () => new Promise((resolve) => setTimeout(resolve, 50))

test('waits for the page being shown, then goes one at a time', async () => {
  const { asked, arrive, page } = recorder()
  preloadInBackground(page('overview'), [page('errors'), page('logs')], 0)
  await waitFor(() => expect(asked).toEqual(['overview']))
  arrive.get('overview')?.(true)
  await waitFor(() => expect(asked).toEqual(['overview', 'errors']))
  arrive.get('errors')?.(true)
  await waitFor(() => expect(asked).toEqual(['overview', 'errors', 'logs']))
})

test('stops when the user leaves', async () => {
  const { asked, arrive, page } = recorder()
  const stop = preloadInBackground(undefined, [page('errors'), page('logs')], 0)
  await waitFor(() => expect(asked).toEqual(['errors']))
  stop()
  arrive.get('errors')?.(true)
  await settle()
  expect(asked).toEqual(['errors'])
})

test('stops at the first page that does not arrive', async () => {
  const { asked, arrive, page } = recorder()
  preloadInBackground(undefined, [page('errors'), page('logs')], 0)
  await waitFor(() => expect(asked).toEqual(['errors']))
  arrive.get('errors')?.(false)
  await settle()
  expect(asked).toEqual(['errors'])
})

test('downloads nothing extra when the browser saves data', async () => {
  Object.defineProperty(navigator, 'connection', {
    value: { saveData: true },
    configurable: true,
  })
  const { asked, page } = recorder()
  preloadInBackground(page('overview'), [page('errors')], 0)
  await settle()
  expect(asked).toEqual([])
})
