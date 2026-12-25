// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Glob } from 'bun'
import { client } from '@/api/client/client.gen'
import { listBackupAlerts } from './backup-alerts'
import { listBackupChildren } from './backup-children'
import { listExternalServiceBackups } from './external-service-backups'
import { getPgUpgrade, getPgUpgradeLogs, listPgUpgrades } from './pg-upgrades'
import { listScheduleRunJobs, listScheduleRuns } from './schedule-runs'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import {
  BACKGROUND_HEADER,
  IN_USE_MS,
  REPORT_MS,
  createSessionActivity,
} from './session-activity'

function setup() {
  let time = 1_000_000
  let keepAlives = 0
  const activity = createSessionActivity({
    keepAlive: () => {
      keepAlives += 1
    },
    now: () => time,
  })
  return {
    activity,
    wait: (ms: number) => {
      time += ms
    },
    marked: () =>
      activity
        .mark(new Request('http://localhost/api/user/me'))
        .headers.has(BACKGROUND_HEADER),
    keepAlives: () => keepAlives,
  }
}

describe('telling the server which requests somebody asked for', () => {
  test('a page nobody touches marks its own refreshes', () => {
    const page = setup()
    expect(page.marked()).toBe(false)
    page.wait(IN_USE_MS + 1)
    expect(page.marked()).toBe(true)
    page.activity.input()
    expect(page.marked()).toBe(false)
  })

  test('input without a request reports itself once per interval', () => {
    const page = setup()
    page.marked()
    page.activity.input()
    expect(page.keepAlives()).toBe(0)

    page.wait(REPORT_MS + 1)
    for (let key = 0; key < 20; key += 1) page.activity.input()
    expect(page.keepAlives()).toBe(1)

    page.wait(REPORT_MS + 1)
    page.activity.input()
    expect(page.keepAlives()).toBe(2)
  })

  test('a request somebody asked for needs no report of its own', () => {
    const page = setup()
    page.wait(REPORT_MS - 1)
    page.marked()
    page.wait(2)
    page.activity.input()
    expect(page.keepAlives()).toBe(0)
  })

  // The server stores a use at most every 30 seconds and adds 60 to the limit
  // (`LAST_SEEN_INTERVAL` and `LAST_SEEN_LAG` in `session_idle.rs`). A request
  // it does not store must not also hide the input that follows for longer
  // than that.
  test('the last input is never further from a stored use than the server allows', () => {
    const [stores, allows] = [30_000, 60_000]
    for (let request = 0; request <= 120_000; request += 5_000) {
      for (let input = request; input <= 240_000; input += 5_000) {
        let time = 0
        let stored = -Infinity
        const serve = () => {
          if (time - stored >= stores) stored = time
        }
        const activity = createSessionActivity({
          keepAlive: serve,
          now: () => time,
        })
        const send = () => {
          const sent = activity.mark(new Request('http://localhost/api/x'))
          if (!sent.headers.has(BACKGROUND_HEADER)) serve()
        }
        send()
        time = request
        activity.input()
        send()
        time = input
        activity.input()
        expect(time - stored).toBeLessThanOrEqual(allows)
      }
    }
  })
})

// What a page loads on a timer has to go through the generated client: only
// that marks its requests, and one poll left unmarked keeps the session of
// every abandoned page alive.
describe('requests on a timer', () => {
  const polled: [string, () => Promise<unknown>][] = [
    ['/backups/alerts', () => listBackupAlerts()],
    ['/backups/1/children', () => listBackupChildren(1)],
    [
      '/backups/external-services/1/backups',
      () => listExternalServiceBackups(1),
    ],
    ['/backups/schedules/1/runs', () => listScheduleRuns(1)],
    ['/backups/schedule-runs/1/jobs', () => listScheduleRunJobs(1)],
    ['/external-services/1/upgrades', () => listPgUpgrades(1)],
    ['/external-services/1/upgrades/2', () => getPgUpgrade(1, 2)],
    ['/external-services/1/upgrades/2/logs', () => getPgUpgradeLogs(1, 2)],
  ]
  test.each(polled)('%s is marked', async (path, read) => {
    const page = setup()
    page.wait(IN_USE_MS + 1)
    const marks: boolean[] = []
    mockApi({
      [`GET ${path}`]: (request) => {
        marks.push(request.headers.has(BACKGROUND_HEADER))
        return jsonResponse({})
      },
    })
    const mark = client.interceptors.request.use(page.activity.mark)
    try {
      await read()
    } finally {
      client.interceptors.request.eject(mark)
    }
    expect(marks).toEqual([true])
  })

  test('nothing reads the API with a plain fetch', async () => {
    const root = `${import.meta.dir}/..`
    const plain: string[] = []
    for await (const file of new Glob('**/*.{ts,tsx}').scan(root)) {
      if (/\.test\.|^api\/client\/|^examples\//.test(file)) continue
      const source = await Bun.file(`${root}/${file}`).text()
      for (const call of source.matchAll(/(?<![\w.])fetch\(\s*[`'"]\/api\//g)) {
        // A request that changes something is one somebody asked for.
        const options = source.slice(call.index, call.index + 400)
        if (!/method: '(POST|PUT|PATCH|DELETE)'/.test(options)) plain.push(file)
      }
    }
    expect(plain).toEqual([])
  })
})
