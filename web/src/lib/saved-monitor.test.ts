// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { QueryClient } from '@tanstack/react-query'
import type { MonitorResponse } from '@/api/client'
import { getMonitorOptions } from '@/api/client/@tanstack/react-query.gen'
import { monitorSaveStarted, showSavedMonitor } from './saved-monitor'

const MONITOR = {
  id: 5,
  project_id: 17,
  name: 'Production',
  check_path: '/',
  accepted_statuses: ['200', '201'],
  failure_threshold: 1,
  next_check_at: '2026-01-01T00:00:00Z',
} as unknown as MonitorResponse

/** A page showing `MONITOR`, and the server it saves to. */
function page() {
  const client = new QueryClient()
  const key = getMonitorOptions({ path: { monitor_id: 5 } }).queryKey
  client.setQueryData(key, MONITOR)
  let stored = MONITOR
  return {
    client,
    shown: () => client.getQueryData<MonitorResponse>(key),
    asksAgain: () => client.getQueryState(key)?.isInvalidated === true,
    /** Send a save: the server stores it now, the page hears back on `answer()`. */
    send: (change: Partial<MonitorResponse>) => {
      const started = monitorSaveStarted(client)
      stored = { ...stored, ...change }
      const saved = stored
      const fields = Object.keys(change) as (keyof MonitorResponse)[]
      return { answer: () => showSavedMonitor(client, saved, fields, started) }
    },
    elsewhere: (change: Partial<MonitorResponse>) => {
      stored = { ...stored, ...change }
    },
  }
}

test('an answer shows the whole monitor, with what another tab saved', async () => {
  const p = page()
  p.elsewhere({ accepted_statuses: ['200', '201', '204'] })
  const shown = await p.send({ failure_threshold: 3 }).answer()
  expect(shown).toEqual(p.shown() as MonitorResponse)
  expect(shown.failure_threshold).toBe(3)
  expect(shown.accepted_statuses).toEqual(['200', '201', '204'])
  expect(p.asksAgain()).toBe(false)
})

test('a late answer keeps another setting saved after it was sent, and the page asks the server', async () => {
  const p = page()
  // The server takes the threshold first: its answer has the old codes.
  const threshold = p.send({ failure_threshold: 3 })
  await p.send({ accepted_statuses: ['200', '204'] }).answer()
  expect(p.asksAgain()).toBe(false)
  const shown = await threshold.answer()
  expect(shown.failure_threshold).toBe(3)
  expect(shown.accepted_statuses).toEqual(['200', '204'])
  // The codes in that answer could as well be newer, saved in another tab.
  expect(p.asksAgain()).toBe(true)
})

test('a setting saved before a request was sent comes from its answer', async () => {
  const p = page()
  await p.send({ accepted_statuses: ['200', '204'] }).answer()
  p.elsewhere({ accepted_statuses: ['200'] })
  const shown = await p.send({ failure_threshold: 3 }).answer()
  expect(shown.accepted_statuses).toEqual(['200'])
})

test('of two saves of one setting, the one sent later stays shown, and the page asks the server', async () => {
  const p = page()
  const first = p.send({ accepted_statuses: ['200', '201', '401'] })
  const second = p.send({ accepted_statuses: ['200', '201', '204'] })
  await second.answer()
  expect(p.shown()?.accepted_statuses).toEqual(['200', '201', '204'])
  expect(p.asksAgain()).toBe(false)

  // What the first save's form goes back to is what is shown, not its answer.
  const shown = await first.answer()
  expect(shown.accepted_statuses).toEqual(['200', '201', '204'])
  expect(p.shown()?.accepted_statuses).toEqual(['200', '201', '204'])
  expect(p.asksAgain()).toBe(true)
})

test('two saves of one setting answered in the order sent need no second look', async () => {
  const p = page()
  const first = p.send({ accepted_statuses: ['200', '201', '401'] })
  const second = p.send({ accepted_statuses: ['200', '201', '204'] })
  await first.answer()
  const shown = await second.answer()
  expect(shown.accepted_statuses).toEqual(['200', '201', '204'])
  expect(p.asksAgain()).toBe(false)
})

test('a monitor not shown yet is shown as answered', async () => {
  const client = new QueryClient()
  const key = getMonitorOptions({ path: { monitor_id: 5 } }).queryKey
  const started = monitorSaveStarted(client)
  const shown = await showSavedMonitor(
    client,
    { ...MONITOR, failure_threshold: 4 },
    ['failure_threshold'],
    started
  )
  expect(shown.failure_threshold).toBe(4)
  expect(client.getQueryData<MonitorResponse>(key)).toEqual(shown)
})
